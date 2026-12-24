use crate::loco_rs::prelude::*;
use async_compression::tokio::bufread;
use capnp::message::ReaderOptions;
use futures::stream::TryStreamExt;
use once_cell::sync::Lazy;
use reqwest::{Client, Response};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    env,
    io::{self, Cursor},
    sync::Arc,
    time::{Duration, Instant},
};
use tempfile::NamedTempFile;
use tokio::{
    io::AsyncReadExt,
    sync::{Mutex, Notify},
};
use tokio_util::io::StreamReader;

use crate::cereal::log_capnp;
use crate::cereal::log_capnp::event as LogEvent;
use crate::common;
use crate::common::ffmpeg::probe_duration_seconds;
use crate::models::_entities::{devices, routes, segments};

pub struct LogSegmentWorker {
    pub ctx: AppContext,
    pub lock_manager: Arc<LockManager>,
    pub client: Arc<Client>,
}
#[derive(Deserialize, Debug, Serialize)]
pub struct LogSegmentWorkerArgs {
    pub internal_file_url: String,
    pub dongle_id: String,
    pub timestamp: String,
    pub segment: String,
    pub file: String,
    pub create_time: i64, // This is the time the call was made to the worker.
}

struct QLogResult {
    car_fingerprint: String,
    git_branch: String,
    git_remote: String,
    git_commit: String,
    openpilot_version: String,
    device_type: log_capnp::init_data::DeviceType,
    start_time: i64,
    end_time: i64,
    total_time: i64,
}

const MAX_QCAM_PROBE_BYTES: usize = 200 * 1024 * 1024;
const QCAM_PROBE_TIMEOUT: Duration = Duration::from_secs(10);
const TS_PACKET_SIZE: usize = 188;
const TS_SYNC_MIN_PACKETS: usize = 4;
const EMPTY_QLOG_ERROR: &str = "qlog contained no readable messages";

use async_trait::async_trait;
use sea_orm::{DatabaseConnection, DbErr};

use super::log_helpers::{increment_param_value, save_device_param};

pub struct LockManager {
    keys: Mutex<HashMap<u32, bool>>,
    notify: Notify,
}

impl LockManager {
    fn new() -> Self {
        LockManager {
            keys: Mutex::new(HashMap::new()),
            notify: Notify::new(),
        }
    }

    pub async fn acquire_advisory_lock(
        &self,
        _db: &DatabaseConnection,
        key: u32,
    ) -> Result<(), DbErr> {
        //let start_time = Instant::now();

        let mut keys = self.keys.lock().await;
        while keys.contains_key(&key) {
            drop(keys);
            //let wait_start = Instant::now();
            self.notify.notified().await;
            keys = self.keys.lock().await;
        }

        // Insert the key to indicate it is locked
        keys.insert(key, true);
        // TODO: Fix the global locking
        // This is the global lock (literally for servers around the globe accessing the same db)
        // tracing::trace!("Attempting to acquire advisory lock with key: {}", key);
        // let sql = format!("SELECT pg_advisory_lock({})", key);
        // db.execute(Statement::from_string(db.get_database_backend(), sql)).await?;
        // tracing::trace!("Successfully acquired advisory lock with key: {}", key);

        Ok(())
    }

    pub async fn release_advisory_lock(
        &self,
        _db: &DatabaseConnection,
        key: u32,
    ) -> Result<(), DbErr> {
        let mut keys = self.keys.lock().await;

        if keys.remove(&key).is_some() {
            self.notify.notify_waiters();
        }

        // tracing::trace!("Releasing advisory lock with key: {}", key);
        // let sql = format!("SELECT pg_advisory_unlock({})", key);
        // db.execute(Statement::from_string(db.get_database_backend(), sql)).await?;
        // tracing::trace!("Successfully released advisory lock with key: {}", key);

        Ok(())
    }
}

async fn device_exists(db: &DatabaseConnection, dongle_id: &str) -> bool {
    match devices::Model::find_device(db, dongle_id).await {
        Ok(_) => true,
        Err(ModelError::EntityNotFound) => {
            tracing::info!("Unregistered device {}", dongle_id);
            false
        }
        Err(e) => {
            tracing::error!("Device lookup failed {}: {}", dongle_id, e);
            false
        }
    }
}

impl worker::AppWorker<LogSegmentWorkerArgs> for LogSegmentWorker {
    fn build(ctx: &AppContext) -> Self {
        static LOCK_MANAGER: Lazy<Arc<LockManager>> = Lazy::new(|| Arc::new(LockManager::new()));
        //pub static CLIENT: Lazy<Arc<Client>> = Lazy::new(|| Arc::new(Client::new()));
        pub static CLIENT: Lazy<Arc<Client>> = Lazy::new(|| {
            Arc::new(
                Client::builder()
                    .tcp_nodelay(true)
                    .connect_timeout(std::time::Duration::from_secs(1))
                    .timeout(std::time::Duration::from_secs(1)) // Response timeout
                    .pool_idle_timeout(Some(std::time::Duration::from_secs(10)))
                    .build()
                    .expect("Failed to create HTTP client"),
            )
        });
        Self {
            ctx: ctx.clone(),
            lock_manager: Arc::clone(&LOCK_MANAGER),
            client: Arc::clone(&CLIENT),
        }
    }
}

#[async_trait]
impl worker::Worker<LogSegmentWorkerArgs> for LogSegmentWorker {
    async fn perform(&self, args: LogSegmentWorkerArgs) -> worker::Result<()> {
        let lock_manager = self.lock_manager.clone();
        let start_time = Instant::now();
        tracing::trace!("Starting QlogParser for URL: {}", args.internal_file_url);
        let client = self.client.clone();
        let api_endpoint: String =
            env::var("API_ENDPOINT").expect("API_ENDPOINT env variable not set");

        if !device_exists(&self.ctx.db, &args.dongle_id).await {
            return Ok(());
        }

        let canonical_route_name = format!("{}|{}", args.dongle_id, args.timestamp);
        let key = super::log_helpers::calculate_advisory_lock_key(&canonical_route_name);
        lock_manager
            .acquire_advisory_lock(&self.ctx.db, key)
            .await
            .map_err(|e| {
                sidekiq::Error::Message(format!("Failed to aquire advisory lock: {}", e))
            })?; // blocks here until lock aquired

        let route_model = match routes::Model::find_route(&self.ctx.db, &canonical_route_name).await
        {
            Ok(route) => route,
            Err(e) => {
                tracing::trace!(
                    "Recieved file for a new route. Adding to DB: {} or Db Error: {}",
                    &canonical_route_name,
                    e
                );
                let default_route_model = routes::Model {
                    fullname: format!("{}|{}", args.dongle_id, args.timestamp),
                    device_dongle_id: args.dongle_id.clone(),
                    url: format!(
                        "{api_endpoint}/connectdata/{}/{}_{}",
                        args.dongle_id, args.dongle_id, args.timestamp
                    ),
                    ..Default::default()
                };
                match default_route_model.add_route_self(&self.ctx.db).await {
                    Ok(route) => route,
                    Err(ModelError::EntityAlreadyExists) => {
                        tracing::debug!(
                            "Route {} added by another process, fetching",
                            &canonical_route_name
                        );
                        match routes::Model::find_route(&self.ctx.db, &canonical_route_name).await {
                            Ok(route) => route,
                            Err(e) => {
                                return Err(sidekiq::Error::Message(format!(
                                    "Route {canonical_route_name} reported as existing but find_route failed: {e}"
                                )));
                            }
                        }
                    }
                    Err(e) => {
                        return Err(sidekiq::Error::Message(format!(
                            "Failed to add route {canonical_route_name}: {e}"
                        )))
                    }
                }
            }
        };
        self.lock_manager
            .release_advisory_lock(&self.ctx.db, key)
            .await
            .map_err(|e| {
                sidekiq::Error::Message(format!("Failed to release advisory lock: {}", e))
            })?;

        let canonical_name = format!("{}|{}--{}", args.dongle_id, args.timestamp, args.segment);
        let key = super::log_helpers::calculate_advisory_lock_key(&canonical_name);
        self.lock_manager
            .acquire_advisory_lock(&self.ctx.db, key)
            .await
            .map_err(|e| {
                sidekiq::Error::Message(format!("Failed to aquire advisory lock: {}", e))
            })?; // blocks here until lock aquired
        let segment = match segments::Model::find_one(&self.ctx.db, &canonical_name).await {
            Ok(segment) => segment, // The segment was added previously so here is the row.
            Err(e) => {
                // Need to add the segment now.
                tracing::trace!(
                    "Received file for a new segment. Adding to DB: {} or DB Error: {}",
                    &canonical_name,
                    e
                );
                let default_segment_model = segments::Model {
                    canonical_name: canonical_name.clone(),
                    canonical_route_name: canonical_route_name.clone(),
                    number: args.segment.parse::<i16>().unwrap_or(0),
                    ..Default::default()
                };
                match default_segment_model.add_segment_self(&self.ctx.db).await {
                    Ok(segment) => segment, // The segment was added and here is the row.
                    Err(ModelError::EntityAlreadyExists) => {
                        tracing::trace!(
                            "Segment {} added by another process, fetching",
                            &canonical_name
                        );
                        match segments::Model::find_one(&self.ctx.db, &canonical_name).await {
                            Ok(segment) => segment,
                            Err(e) => {
                                return Err(sidekiq::Error::Message(format!(
                                    "Segment {canonical_name} reported as existing but find_one failed: {e}"
                                )));
                            }
                        }
                    }
                    Err(e) => {
                        return Err(sidekiq::Error::Message(format!(
                            "Failed to add segment {canonical_name}: {e}"
                        )))
                    }
                }
            }
        };

        // Make sure we have the data in the key value store. Maybe not needed later
        let response = match client.get(&args.internal_file_url).send().await {
            Ok(r) if r.status().is_success() => r,
            Ok(r) => {
                tracing::trace!("GET {} -> {}", args.internal_file_url, r.status());
                return Ok(());
            }
            Err(e) => {
                tracing::error!("GET {} failed: {}", args.internal_file_url, e);
                return Err(sidekiq::Error::Message(e.to_string()));
            }
        };

        let mut seg = segment.into_active_model();
        //let mut ignore_uploads = None;
        let mut qlog_result: Option<QLogResult> = None;
        match args.file.as_str() {
            "rlog.bz2" | "rlog.zst" => {
                seg.rlog_url = ActiveValue::Set(format!(
                    "{api_endpoint}/connectdata/rlog/{}/{}/{}/{}",
                    args.dongle_id, args.timestamp, args.segment, args.file
                ));
                // match anonamize_rlog(&self.ctx, response, &client, &args).await {
                //     Ok(_) => (),
                //     Err(e) => return Err(sidekiq::Error::Message("Failed to anonamize rlog: ".to_string() + &e.to_string())),
                // }
            }
            "qlog.bz2" | "qlog.zst" => {
                qlog_result = match handle_qlog(&mut seg, response, &args, &self.ctx, &client).await
                {
                    Ok(qlog_result) => qlog_result,
                    Err(e) => {
                        tracing::error!("Failed to handle qlog: {}", &e.to_string());
                        return Err(sidekiq::Error::Message(
                            "Failed to handle qlog: ".to_string() + &e.to_string(),
                        ));
                    }
                };
            }
            "qcamera.ts" => {
                match get_qcam_duration(response).await {
                    Ok(duration) => seg.qcam_duration = ActiveValue::Set(duration),
                    Err(_e) => tracing::error!("failed to get duration"),
                }
                seg.qcam_url = ActiveValue::Set(format!(
                    "{api_endpoint}/connectdata/qcam/{}/{}/{}/{}",
                    args.dongle_id, args.timestamp, args.segment, args.file
                ));
            }
            "fcamera.hevc" => {
                seg.fcam_url = ActiveValue::Set(format!(
                    "{api_endpoint}/connectdata/fcam/{}/{}/{}/{}",
                    args.dongle_id, args.timestamp, args.segment, args.file
                ))
            }
            "dcamera.hevc" => {
                seg.dcam_url = ActiveValue::Set(format!(
                    "{api_endpoint}/connectdata/dcam/{}/{}/{}/{}",
                    args.dongle_id, args.timestamp, args.segment, args.file
                ))
            }
            "ecamera.hevc" => {
                seg.ecam_url = ActiveValue::Set(format!(
                    "{api_endpoint}/connectdata/ecam/{}/{}/{}/{}",
                    args.dongle_id, args.timestamp, args.segment, args.file
                ))
            }
            f => {
                tracing::error!("Got invalid file type: {}", f);
                //ignore_uploads = Some(true);
                return Ok(());
            } // TODO: Mark for immediate deletion and block this user
        }
        //let seg_active_model = seg.into_active_model();
        match seg.update(&self.ctx.db).await {
            Ok(_) => (),
            Err(e) => {
                tracing::error!(
                    "Failed to update segment: {}. DB Error: {}",
                    &args.internal_file_url,
                    e.to_string()
                );
                return Err(sidekiq::Error::Message(e.to_string()));
            }
        }
        let segment_models = match segments::Model::find_segments_by_route(
            &self.ctx.db,
            &route_model.fullname,
        )
        .await
        {
            Ok(segments) => {
                //segments.retain(|segment| segment.qlog_url != ""); // exclude ones wher the qlog is missing
                segments
            }
            Err(e) => {
                tracing::error!(
                    "Failed to get segment models for route: {}. DB Error {}",
                    &route_model.fullname,
                    e.to_string()
                );
                return Err(sidekiq::Error::Message(e.to_string()));
            }
        };
        if route_has_any_uploads(&segment_models) {
            let mut active_route_model = route_model.into_active_model();
            if let Some(log) = qlog_result {
                active_route_model.platform = ActiveValue::Set(log.car_fingerprint);
                active_route_model.git_remote = ActiveValue::Set(if log.git_remote.is_empty() {
                    None
                } else {
                    Some(log.git_remote)
                });
                active_route_model.git_commit = ActiveValue::Set(if log.git_commit.is_empty() {
                    None
                } else {
                    Some(log.git_commit)
                });
                active_route_model.git_branch = ActiveValue::Set(if log.git_branch.is_empty() {
                    None
                } else {
                    Some(log.git_branch)
                });
            }
            //let mut active_device_model = device_model.into_active_model();
            update_route_info(&self.ctx, &mut active_route_model, &segment_models).await?;
            //update_device_info(&self.ctx, &mut active_device_model, &active_route_model, &ignore_uploads).await?;

            match active_route_model.update(&self.ctx.db).await {
                Ok(_) => (),
                Err(e) => {
                    tracing::error!(
                        "Failed to update active route model. DB Error {}",
                        e.to_string()
                    );
                    return Err(sidekiq::Error::Message(e.to_string()));
                }
            }
        } else {
            tracing::warn!(
                route = %route_model.fullname,
                file = %args.internal_file_url,
                "Deleting route because all segment upload URLs are empty"
            );
            routes::Model::delete_route(&self.ctx.db, &route_model.fullname)
                .await
                .map_err(|e| {
                    sidekiq::Error::Message(format!(
                        "Failed to delete empty route {}: {}",
                        route_model.fullname, e
                    ))
                })?;
        }
        self.lock_manager
            .release_advisory_lock(&self.ctx.db, key)
            .await
            .map_err(|e| {
                sidekiq::Error::Message(format!("Failed to release advisory lock: {}", e))
            })?;

        //active_device_model.update(&self.ctx.db).await.map_err(|e| sidekiq::Error::Message(e.to_string()))?;
        tracing::info!(
            "Completed unlogging: {} in {:?}",
            args.internal_file_url,
            start_time.elapsed()
        );
        return Ok(());
    }
}

async fn update_route_info(
    _ctx: &AppContext,
    active_route_model: &mut routes::ActiveModel,
    segment_models: &Vec<segments::Model>,
) -> worker::Result<()> {
    // First segment in route
    if let Some(first_seg) = segment_models.first() {
        active_route_model.start_time = ActiveValue::Set(
            chrono::DateTime::from_timestamp_millis(first_seg.start_time_utc_millis)
                .map(|dt| dt.naive_utc()),
        );
        active_route_model.start_time_utc_millis =
            ActiveValue::Set(first_seg.start_time_utc_millis);
        active_route_model.start_lat = ActiveValue::Set(first_seg.start_lat);
        active_route_model.start_lng = ActiveValue::Set(first_seg.start_lng);
    } else {
        tracing::error!("segment_models is empty!");
        return Err(sidekiq::Error::Message(
            "segment_models is empty!".to_string(),
        ));
    }
    // last segment in route
    if let Some(mut last_seg) = segment_models.last() {
        last_seg = if last_seg.end_time_utc_millis == 0 && segment_models.len() > 1 {
            &segment_models[segment_models.len() - 2] // Sometimes the last seg is too short to have gps
        } else {
            last_seg
        };
        active_route_model.end_time = ActiveValue::Set(
            chrono::DateTime::from_timestamp_millis(last_seg.end_time_utc_millis)
                .map(|dt| dt.naive_utc()),
        );
        active_route_model.end_time_utc_millis = ActiveValue::Set(last_seg.end_time_utc_millis);
        active_route_model.end_lat = ActiveValue::Set(last_seg.end_lat);
        active_route_model.end_lng = ActiveValue::Set(last_seg.end_lng);
    }
    // all segments in route
    let mut segment_start_times = vec![];
    let mut segment_end_times = vec![];
    let mut segment_numbers = vec![];
    let mut miles = 0.0;
    let mut calculated_start_time = 0;

    let mut gps_seen = false;
    for segment_model in segment_models {
        segment_numbers.push(segment_model.number);

        if segment_model.hpgps {
            miles += segment_model.miles;
            if !gps_seen {
                gps_seen = true;
                active_route_model.hpgps = ActiveValue::Set(true);
                calculated_start_time =
                    segment_model.start_time_utc_millis - (segment_model.number as i64 * 60000);
                active_route_model.start_time_utc_millis = ActiveValue::Set(calculated_start_time);
                active_route_model.start_time = ActiveValue::Set(
                    chrono::DateTime::from_timestamp_millis(calculated_start_time)
                        .map(|dt| dt.naive_utc()),
                );
                active_route_model.start_lat = ActiveValue::Set(segment_model.start_lat);
                active_route_model.start_lng = ActiveValue::Set(segment_model.start_lng);
            }

            active_route_model.end_time = ActiveValue::Set(
                chrono::DateTime::from_timestamp_millis(segment_model.end_time_utc_millis)
                    .map(|dt| dt.naive_utc()),
            );
            active_route_model.end_time_utc_millis =
                ActiveValue::Set(segment_model.end_time_utc_millis);
            active_route_model.end_lat = ActiveValue::Set(segment_model.end_lat);
            active_route_model.end_lng = ActiveValue::Set(segment_model.end_lng);
        }

        if !segment_model.qlog_url.is_empty() {
            active_route_model.maxqlog = ActiveValue::Set(segment_model.number as i32);
        }
        if !segment_model.rlog_url.is_empty() {
            active_route_model.maxlog = ActiveValue::Set(segment_model.number as i32);
        }
        if !segment_model.qcam_url.is_empty() {
            active_route_model.maxqcamera = ActiveValue::Set(segment_model.number as i32);
        }
        if !segment_model.fcam_url.is_empty() {
            active_route_model.maxcamera = ActiveValue::Set(segment_model.number as i32);
        }
        if !segment_model.dcam_url.is_empty() {
            active_route_model.maxdcamera = ActiveValue::Set(segment_model.number as i32);
        }
        if !segment_model.ecam_url.is_empty() {
            active_route_model.maxecamera = ActiveValue::Set(segment_model.number as i32);
        }
    }
    // if any segment has can then the route has can
    active_route_model.can = ActiveValue::Set(segment_models.iter().any(|s| s.can));

    // We have looped through all the segments. If none have gps, then we need
    // to set the start time based on the first segment created_at which
    // is the time the first segment was uploaded. created_at is in naive UTC
    if !gps_seen {
        let first_seg = segment_models.first().unwrap();
        let created_time = first_seg.created_at.and_utc().timestamp_millis();
        active_route_model.start_time_utc_millis = ActiveValue::Set(created_time);
        active_route_model.start_time = ActiveValue::Set(Some(first_seg.created_at));
        calculated_start_time = created_time - (first_seg.number as i64 * 60000);
        // first segment number may not be 0
    }

    for segment_model in segment_models {
        let (seg_start_time, seg_end_time) = if segment_model.hpgps {
            (
                segment_model.start_time_utc_millis,
                segment_model.start_time_utc_millis,
            )
        } else {
            let base_time = calculated_start_time + (segment_model.number as i64 * 60000);
            (base_time, base_time + 60000)
        };

        segment_start_times.push(seg_start_time);
        segment_end_times.push(seg_end_time);
    }

    active_route_model.length = ActiveValue::Set(miles);
    active_route_model.segment_start_times = ActiveValue::Set(segment_start_times.into());
    active_route_model.segment_end_times = ActiveValue::Set(segment_end_times.into());
    active_route_model.segment_numbers = ActiveValue::Set(segment_numbers.into());
    Ok(())
}

fn route_has_any_uploads(segment_models: &[segments::Model]) -> bool {
    segment_models.iter().any(segment_has_any_upload)
}

fn segment_has_any_upload(segment: &segments::Model) -> bool {
    !segment.qlog_url.is_empty()
        || !segment.rlog_url.is_empty()
        || !segment.qcam_url.is_empty()
        || !segment.fcam_url.is_empty()
        || !segment.dcam_url.is_empty()
        || !segment.ecam_url.is_empty()
}

async fn handle_qlog(
    seg: &mut segments::ActiveModel,
    response: Response,
    args: &LogSegmentWorkerArgs,
    ctx: &AppContext,
    client: &Client,
) -> worker::Result<Option<QLogResult>> {
    let bytes_stream = response.bytes_stream().map_err(std::io::Error::other);
    let stream_reader = StreamReader::new(bytes_stream);
    let decoder: std::pin::Pin<Box<dyn tokio::io::AsyncRead + Send>> =
        if args.file.ends_with(".bz2") {
            Box::pin(bufread::BzDecoder::new(stream_reader))
        } else if args.file.ends_with(".zst") {
            Box::pin(bufread::ZstdDecoder::new(stream_reader))
        } else {
            return Err(sidekiq::Error::Message("Invalid file type".to_string()));
        };

    const MAX_DECOMPRESSED_BYTES: u64 = 128 * 1024 * 1024;
    let mut decoder = tokio::io::AsyncReadExt::take(decoder, MAX_DECOMPRESSED_BYTES + 1);
    let mut decompressed_data = Vec::new();

    if let Err(e) = decoder.read_to_end(&mut decompressed_data).await {
        if is_truncated_stream_error(&e) {
            if decompressed_data.is_empty() {
                tracing::warn!(
                    route = %format!("{}|{}", args.dongle_id, args.timestamp),
                    segment = %args.segment,
                    error = %e,
                    "Skipping truncated qlog with no decodable payload"
                );
                return Ok(None);
            }
            tracing::warn!(
                route = %format!("{}|{}", args.dongle_id, args.timestamp),
                segment = %args.segment,
                decoded_bytes = decompressed_data.len(),
                error = %e,
                "qlog stream ended early; continuing with partial payload"
            );
        } else {
            return Err(sidekiq::Error::Message(e.to_string()));
        }
    }

    if decompressed_data.len() as u64 > MAX_DECOMPRESSED_BYTES {
        return Err(sidekiq::Error::Message(
            "Decompressed qlog exceeds 128 MiB limit".to_string(),
        ));
    }

    if decompressed_data.is_empty() {
        tracing::warn!(
            route = %format!("{}|{}", args.dongle_id, args.timestamp),
            segment = %args.segment,
            "Skipping qlog because decompressed payload is empty"
        );
        return Ok(None);
    }

    match parse_qlog(client, seg, decompressed_data, args, ctx).await {
        Ok(result) => Ok(Some(result)),
        Err(e) => {
            if e.to_string().contains(EMPTY_QLOG_ERROR) {
                tracing::warn!(
                    route = %format!("{}|{}", args.dongle_id, args.timestamp),
                    segment = %args.segment,
                    "Skipping qlog because payload had no readable capnp messages"
                );
                Ok(None)
            } else {
                Err(e)
            }
        }
    }
}

fn is_truncated_stream_error(error: &io::Error) -> bool {
    if error.kind() == io::ErrorKind::UnexpectedEof {
        return true;
    }

    let message = error.to_string().to_lowercase();
    message.contains("stream did not finish")
        || message.contains("premature end")
        || message.contains("unexpected end of file")
        || message.contains("unexpected eof")
}

impl Default for QLogResult {
    fn default() -> Self {
        Self {
            car_fingerprint: "mock".to_string(),
            git_branch: "".to_string(),
            git_remote: "".to_string(),
            git_commit: "".to_string(),
            openpilot_version: "".to_string(),
            device_type: log_capnp::init_data::DeviceType::Unknown,
            start_time: -1,
            end_time: -1,
            total_time: 0,
        }
    }
}

async fn parse_qlog(
    client: &Client,
    seg: &mut segments::ActiveModel,
    decompressed_data: Vec<u8>,
    args: &LogSegmentWorkerArgs,
    _ctx: &AppContext,
) -> worker::Result<QLogResult> {
    let api_endpoint = env::var("API_ENDPOINT").expect("API_ENDPOINT env variable not set");
    seg.ulog_url = ActiveValue::Set(common::mkv_helpers::get_mkv_file_url(&format!(
        "{}_{}--{}--{}",
        args.dongle_id, args.timestamp, args.segment, args.file
    )));
    seg.qlog_url = ActiveValue::Set(format!(
        "{api_endpoint}/connectdata/qlog/{}/{}/{}/{}",
        args.dongle_id, args.timestamp, args.segment, args.file
    ));

    let mut cursor = Cursor::new(decompressed_data);
    let mut onroad_mono_time: Option<u64> = None;
    let mut first_mono_time: Option<u64> = None;
    let mut user_bookmark_times: Vec<u64> = Vec::new();
    let mut bookmark_button_times: Vec<u64> = Vec::new();
    let mut gps_seen = false;
    let mut thumbnails: Vec<Vec<u8>> = Vec::new();
    let mut total_meters_traveled = 0.0; // gets converted to miles
    let mut last_lat = None;
    let mut last_lng = None;
    let mut coordinates: Vec<serde_json::Value> = Vec::new();
    let mut events: Vec<serde_json::Value> = Vec::new();
    let mut qlog_result = QLogResult {
        ..Default::default()
    };

    // Track state to collapse consecutive identical events
    let mut last_state: Option<(bool, i32)> = None; // (enabled, alertStatus)
    let mut last_event_idx: Option<usize> = None; // Index of the last emitted event
    let mut readable_messages = 0usize;

    while let Ok(message_reader) =
        capnp::serialize::read_message(&mut cursor, ReaderOptions::default())
    {
        let event = match message_reader.get_root::<LogEvent::Reader>() {
            Ok(event) => event,
            Err(e) => {
                tracing::warn!("Failed to get root: {:?}", e);
                continue;
            } // Skip parsing if we can't get the root
        };
        readable_messages += 1;

        match event.which() {
            Err(_e) => {
                //tracing::trace!("Event type not in schema: {:?}", e);
                continue; // Skip this iteration if matching fails. This happends often
            }
            Ok(event_type) => {
                let log_mono_time = event.get_log_mono_time();
                if first_mono_time.is_none() {
                    first_mono_time = Some(log_mono_time);
                }
                match event_type {
                    LogEvent::GpsLocationExternal(gps) | LogEvent::GpsLocation(gps) => {
                        if let Ok(gps) = gps {
                            let gps_ts = gps.get_unix_timestamp_millis();
                            if (gps.get_flags() % 2 == 1) || gps.get_has_fix() {
                                // has fix
                                let lat = gps.get_latitude();
                                let lng = gps.get_longitude();
                                let speed = gps.get_speed();
                                if !gps_seen {
                                    // gps_seen is false the first time
                                    gps_seen = true;
                                    seg.hpgps = ActiveValue::Set(true);
                                    seg.start_time_utc_millis = ActiveValue::Set(gps_ts);
                                    seg.start_lat = ActiveValue::Set(lat);
                                    seg.start_lng = ActiveValue::Set(lng);
                                }

                                // Calculate distance if we have previous coordinates
                                if let (Some(last_lat), Some(last_lng)) = (last_lat, last_lng) {
                                    let meters = super::log_helpers::haversine_distance(
                                        last_lat, last_lng, lat, lng,
                                    );
                                    total_meters_traveled += meters;

                                    if let Some(onroad_mono_time) = onroad_mono_time {
                                        let route_time = log_mono_time
                                            .saturating_sub(onroad_mono_time)
                                            / 1_000_000_000; // time since the start of route
                                        coordinates.push(serde_json::json!({
                                            "t": route_time,
                                            "lat": lat,
                                            "lng": lng,
                                            "speed": speed,
                                            "dist": meters,
                                        }));
                                    }
                                }

                                // Update last coordinates
                                last_lat = Some(lat);
                                last_lng = Some(lng);
                            } else if qlog_result.start_time == -1 {
                                qlog_result.start_time = gps_ts;
                                seg.start_time_utc_millis =
                                    ActiveValue::Set(qlog_result.start_time);
                            }
                            if qlog_result.end_time < gps_ts {
                                qlog_result.end_time = gps_ts;
                                seg.end_time_utc_millis = ActiveValue::Set(gps_ts);
                            }
                        }
                    }
                    LogEvent::DeviceState(device_state) => {
                        if let Ok(device_state) = device_state {
                            if device_state.get_started() {
                                onroad_mono_time = Some(device_state.get_started_mono_time());
                            }
                        }
                    }
                    LogEvent::Thumbnail(thumbnail) => {
                        // take the jpg and add it to the array of the other jpgs.
                        // after we get all the jpgs, put them together into a 1x12 jpg and downscale to 1280x96
                        if let Ok(thumbnail) = thumbnail {
                            // Assuming the thumbnail data is a JPEG image
                            let image_data = thumbnail.get_thumbnail().map_err(Box::from)?; // len is 9682
                                                                                            //let img = image::load_from_memory(image_data).map_err(Box::from)?; // len is 436692
                            thumbnails.push(image_data.to_vec());
                        }
                    }
                    LogEvent::CarParams(car_params) => {
                        qlog_result.car_fingerprint = car_params
                            .ok()
                            .and_then(|params| params.get_car_fingerprint().ok())
                            .map_or_else(String::new, |fp| fp.to_string().unwrap_or_default());
                    }
                    LogEvent::InitData(init_data) => {
                        if let Ok(init_data) = init_data {
                            qlog_result.git_branch = init_data
                                .get_git_branch()
                                .ok()
                                .map_or_else(String::new, |d| d.to_string().unwrap_or_default());
                            qlog_result.git_commit = init_data
                                .get_git_commit()
                                .ok()
                                .map_or_else(String::new, |d| d.to_string().unwrap_or_default());
                            qlog_result.git_remote = init_data
                                .get_git_remote()
                                .ok()
                                .map_or_else(String::new, |d| d.to_string().unwrap_or_default());
                            qlog_result.openpilot_version = init_data
                                .get_version()
                                .ok()
                                .map_or_else(String::new, |d| d.to_string().unwrap_or_default());
                            qlog_result.device_type = init_data
                                .get_device_type()
                                .ok()
                                .unwrap_or(log_capnp::init_data::DeviceType::Unknown);

                            let params = init_data.get_params().ok();

                            if let Some(params) = params {
                                if let Ok(entries) = params.get_entries() {
                                    handle_device_params(&args.dongle_id, entries);
                                }
                            }
                        }
                    }
                    LogEvent::OnroadEvents(_onroad_event) => {}
                    LogEvent::SelfdriveState(selfdrive_state) => {
                        if let Ok(selfdrive_state) = selfdrive_state {
                            // Track the engagement state and alert status from SelfdriveState
                            let new_enabled = selfdrive_state.get_enabled();
                            let engageable = selfdrive_state.get_engageable();

                            // Extract alert status
                            let mut alert_status = match selfdrive_state.get_alert_status().ok() {
                                Some(log_capnp::selfdrive_state::AlertStatus::Normal) => 0,
                                Some(log_capnp::selfdrive_state::AlertStatus::UserPrompt) => 1,
                                Some(log_capnp::selfdrive_state::AlertStatus::Critical) => 2,
                                _ => 0,
                            };

                            // If there's an alert (alertSize is not None), set to critical
                            if let Ok(alert_size) = selfdrive_state.get_alert_size() {
                                if alert_size != log_capnp::selfdrive_state::AlertSize::None
                                    && !engageable
                                {
                                    alert_status = alert_status.max(1);
                                }
                            }

                            let new_state = (new_enabled, alert_status);

                            if let Some(onroad_mono_time) = onroad_mono_time {
                                let route_offset_millis =
                                    log_mono_time.saturating_sub(onroad_mono_time) / 1_000_000;

                                // Check if state changed or if this is the first event
                                if last_state.is_none() || last_state.as_ref() != Some(&new_state) {
                                    // If we have a previous event, update its end_route_offset_millis
                                    if let Some(idx) = last_event_idx {
                                        if let Some(event) = events.get_mut(idx) {
                                            if let Some(data) = event.get_mut("data") {
                                                data["end_route_offset_millis"] =
                                                    serde_json::json!(route_offset_millis);
                                            }
                                        }
                                    }

                                    // Emit new engagement state
                                    events.push(serde_json::json!({
                                        "type": "state",
                                        "time": log_mono_time,
                                        "route_offset_millis": route_offset_millis,
                                        "data": {
                                            "state": if new_enabled { "enabled" } else { "disabled" },
                                            "enabled": new_enabled,
                                            "alertStatus": alert_status,
                                        }
                                    }));

                                    last_state = Some(new_state);
                                    last_event_idx = Some(events.len() - 1);
                                } else {
                                    // State didn't change, just update the end time of current event
                                    if let Some(idx) = last_event_idx {
                                        if let Some(event) = events.get_mut(idx) {
                                            if let Some(data) = event.get_mut("data") {
                                                data["end_route_offset_millis"] =
                                                    serde_json::json!(route_offset_millis);
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    LogEvent::UserBookmark(_) => {
                        user_bookmark_times.push(log_mono_time);
                    }
                    LogEvent::BookmarkButton(_) => {
                        bookmark_button_times.push(log_mono_time);
                    }
                    LogEvent::Can(_) => {
                        seg.can = ActiveValue::Set(true);
                    }
                    LogEvent::PandaStates(_) => {}
                    LogEvent::Sendcan(_) => {}
                    LogEvent::ErrorLogMessage(_) => {}
                    LogEvent::LogMessage(_) => {}
                    LogEvent::LiveParameters(_) => {}
                    LogEvent::LiveTorqueParameters(_) => {}
                    LogEvent::ManagerState(_) => {}
                    LogEvent::NavInstruction(_) => {}
                    LogEvent::UploaderState(_) => {}
                    LogEvent::QcomGnss(_) => {}
                    _ => continue, //writeln!(writer, "{:#?}", event).map_err(Box::from)?, // unlog everything?
                }
            }
        }
    }

    if readable_messages == 0 {
        return Err(sidekiq::Error::Message(EMPTY_QLOG_ERROR.to_string()));
    }

    let segment_num = args.segment.parse::<u64>().unwrap_or(0);
    merge_and_append_bookmarks(
        &mut events,
        &user_bookmark_times,
        &bookmark_button_times,
        onroad_mono_time,
        first_mono_time,
        segment_num,
    );

    if let (Some(last_lat), Some(last_lng)) = (last_lat, last_lng) {
        seg.end_lat = ActiveValue::Set(last_lat);
        seg.end_lng = ActiveValue::Set(last_lng);
        seg.miles = ActiveValue::Set((total_meters_traveled * 0.000621371) as f32);
    }

    let coords_url = common::mkv_helpers::get_mkv_file_url(&format!(
        "{}_{}--{}--coords.json",
        args.dongle_id, args.timestamp, args.segment
    ));

    let events_url = common::mkv_helpers::get_mkv_file_url(&format!(
        "{}_{}--{}--events.json",
        args.dongle_id, args.timestamp, args.segment
    ));

    let img_bytes = if thumbnails.is_empty() {
        None
    } else {
        Some(
            tokio::task::spawn_blocking(move || {
                use image::codecs::jpeg::JpegEncoder;
                use image::imageops::FilterType;
                use image::{GenericImage, ImageBuffer, Rgba};

                const TILE_WIDTH: u32 = 128;
                const TILE_HEIGHT: u32 = 80;

                let downscaled: Vec<ImageBuffer<Rgba<u8>, Vec<u8>>> = thumbnails
                    .iter()
                    .map(|image_data| {
                        let img =
                            image::load_from_memory(image_data).expect("Failed to load image");
                        img.resize_exact(TILE_WIDTH, TILE_HEIGHT, FilterType::Lanczos3)
                            .to_rgba8()
                    })
                    .collect();

                let combined_width = TILE_WIDTH * downscaled.len() as u32;
                let mut stitched = ImageBuffer::new(combined_width, TILE_HEIGHT);

                for (i, thumbnail) in downscaled.iter().enumerate() {
                    let x = i as u32 * TILE_WIDTH;
                    stitched
                        .copy_from(thumbnail, x, 0)
                        .expect("copy_from failed");
                }

                let mut bytes = Vec::new();
                let mut encoder = JpegEncoder::new_with_quality(&mut bytes, 80);
                encoder.encode_image(&stitched).expect("jpeg encode failed");
                bytes
            })
            .await
            .unwrap(),
        )
    };

    let sprite_url = common::mkv_helpers::get_mkv_file_url(&format!(
        "{}_{}--{}--sprite.jpg",
        args.dongle_id, args.timestamp, args.segment
    ));

    let sprite_upload = async move {
        if let Some(img_bytes) = img_bytes {
            upload_data(client, &sprite_url, img_bytes).await;
        }
    };

    let coords_bytes = serde_json::to_vec(&coordinates)
        .map_err(|e| sidekiq::Error::Message(format!("coords serialize failed: {}", e)))?;
    let events_bytes = serde_json::to_vec(&events)
        .map_err(|e| sidekiq::Error::Message(format!("events serialize failed: {}", e)))?;

    tokio::join!(
        upload_data(client, &coords_url, coords_bytes),
        upload_data(client, &events_url, events_bytes),
        sprite_upload
    );

    qlog_result.total_time = coordinates
        .last()
        .and_then(|last_coordinate| last_coordinate.get("t"))
        .and_then(|t| t.as_i64()) // Convert to i64 if it's a number
        .unwrap_or(0); // Default to 0 in case of any error

    Ok(qlog_result)
}

async fn upload_data(client: &Client, url: &str, body: Vec<u8>) {
    match client.put(url).body(body).send().await {
        Ok(response) => {
            let status = response.status();
            if status.is_success() {
                tracing::trace!("Uploaded data to {} with status {}", url, status);
            } else {
                tracing::error!("Failed to upload data to {} with status {}", url, status);
            }
        }
        Err(e) => {
            tracing::error!(
                url = %url,
                error = %e,
                debug = ?e,
                is_connect = e.is_connect(),
                is_timeout = e.is_timeout(),
                is_request = e.is_request(),
                is_body = e.is_body(),
                "Request failed"
            );
        }
    }
}

async fn get_qcam_duration(response: Response) -> Result<f32, io::Error> {
    let response = response.error_for_status().map_err(io::Error::other)?;

    // Buffer the payload first so we can enforce strict limits before probing media metadata.
    let mut body = Vec::new();
    let mut stream = response.bytes_stream();

    while let Some(chunk) = stream.try_next().await.map_err(|e| {
        tracing::error!(error = %e, "qcam stream error");
        io::Error::other(e)
    })? {
        if body.len().saturating_add(chunk.len()) > MAX_QCAM_PROBE_BYTES {
            return Err(io::Error::other(format!(
                "qcam payload exceeds probe limit ({} bytes)",
                MAX_QCAM_PROBE_BYTES
            )));
        }
        body.extend_from_slice(&chunk);
    }

    if body.is_empty() {
        return Err(io::Error::other("qcam payload is empty"));
    }

    if !looks_like_mpeg_ts(&body) {
        return Err(io::Error::other(
            "qcam payload failed MPEG-TS signature validation",
        ));
    }

    let temp_file = NamedTempFile::new()?;
    let temp_path = temp_file.path().to_path_buf();
    tokio::task::spawn_blocking(move || std::fs::write(temp_path, body))
        .await
        .map_err(io::Error::other)?
        .map_err(io::Error::other)?;

    probe_duration_seconds(temp_file.path(), QCAM_PROBE_TIMEOUT).await
}

fn looks_like_mpeg_ts(data: &[u8]) -> bool {
    if data.len() < TS_PACKET_SIZE * TS_SYNC_MIN_PACKETS {
        return false;
    }

    let max_offset = TS_PACKET_SIZE.min(data.len().saturating_sub(TS_PACKET_SIZE));
    for offset in 0..=max_offset {
        if data[offset] != 0x47 {
            continue;
        }

        let mut packets = 0usize;
        let mut idx = offset;
        while idx < data.len() {
            if data[idx] != 0x47 {
                break;
            }

            packets += 1;
            if packets >= TS_SYNC_MIN_PACKETS {
                return true;
            }
            idx += TS_PACKET_SIZE;
        }
    }

    false
}

fn handle_device_params<'a>(
    dongle_id: &str,
    entries: capnp::struct_list::Reader<
        'a,
        crate::cereal::log_capnp::map::entry::Owned<capnp::text::Owned, capnp::data::Owned>,
    >,
) {
    for entry in entries.iter() {
        if let Ok(key) = entry.get_key() {
            let key_str = key.to_str().unwrap_or_default();
            // Skip keys containing "key" or "Key"
            if key_str.contains("key")
                || key_str.contains("Key")
                || key_str.contains("GPS")
                || key_str.contains("GithubUsername")
            {
                continue;
            }
            if let Ok(value) = entry.get_value() {
                let string = String::from_utf8(value.to_vec()).unwrap_or_default();
                if string.len() > 24 {
                    continue;
                }
                increment_param_value(key_str, &string);
                // Also just save the key and value for that device
                save_device_param(dongle_id, key_str, &string);
            }
        }
    }
}

const BOOKMARK_DEDUP_NS: u64 = 500_000_000;

fn merge_and_append_bookmarks(
    events: &mut Vec<serde_json::Value>,
    user_bookmarks: &[u64],
    bookmark_buttons: &[u64],
    onroad_mono_time: Option<u64>,
    first_mono_time: Option<u64>,
    segment_num: u64,
) {
    if user_bookmarks.is_empty() && bookmark_buttons.is_empty() {
        return;
    }

    let Some(base_mono_time) = onroad_mono_time.or_else(|| {
        first_mono_time
            .map(|first| first.saturating_sub(segment_num.saturating_mul(60_000_000_000)))
    }) else {
        return;
    };

    let mut merged: Vec<u64> = user_bookmarks.to_vec();
    for &btn_ts in bookmark_buttons {
        let is_dup = merged
            .iter()
            .any(|&bm_ts| bm_ts.abs_diff(btn_ts) <= BOOKMARK_DEDUP_NS);
        if !is_dup {
            merged.push(btn_ts);
        }
    }
    merged.sort_unstable();
    merged.dedup_by(|a, b| a.abs_diff(*b) <= BOOKMARK_DEDUP_NS);

    for ts in merged {
        let route_offset_millis = ts.saturating_sub(base_mono_time) / 1_000_000;
        events.push(serde_json::json!({
            "type": "user_bookmark",
            "time": ts,
            "route_offset_millis": route_offset_millis,
            "data": {},
        }));
    }

    events.sort_by_key(|ev| {
        ev.get("route_offset_millis")
            .and_then(|v| v.as_u64())
            .unwrap_or(0)
    });
}

#[cfg(test)]
mod tests {
    use super::{
        is_truncated_stream_error, looks_like_mpeg_ts, merge_and_append_bookmarks,
        route_has_any_uploads, segment_has_any_upload, TS_PACKET_SIZE, TS_SYNC_MIN_PACKETS,
    };
    use crate::cereal::log_capnp::event as LogEvent;
    use crate::models::_entities::segments;
    use capnp::message::{Builder, ReaderOptions};
    use std::io::{self, Cursor};

    #[test]
    fn accepts_mpeg_ts_with_aligned_sync_bytes() {
        let mut payload = vec![0u8; TS_PACKET_SIZE * TS_SYNC_MIN_PACKETS];
        for packet_index in 0..TS_SYNC_MIN_PACKETS {
            payload[packet_index * TS_PACKET_SIZE] = 0x47;
        }

        assert!(looks_like_mpeg_ts(&payload));
    }

    #[test]
    fn accepts_mpeg_ts_with_initial_offset() {
        let offset = 7;
        let mut payload = vec![0u8; offset + (TS_PACKET_SIZE * TS_SYNC_MIN_PACKETS)];
        for packet_index in 0..TS_SYNC_MIN_PACKETS {
            payload[offset + (packet_index * TS_PACKET_SIZE)] = 0x47;
        }

        assert!(looks_like_mpeg_ts(&payload));
    }

    #[test]
    fn rejects_non_mpeg_ts_payload() {
        let payload = vec![0x00u8; TS_PACKET_SIZE * TS_SYNC_MIN_PACKETS];
        assert!(!looks_like_mpeg_ts(&payload));
    }

    #[test]
    fn rejects_too_short_payload() {
        let payload = vec![0x47u8; TS_PACKET_SIZE * (TS_SYNC_MIN_PACKETS - 1)];
        assert!(!looks_like_mpeg_ts(&payload));
    }

    #[test]
    fn detects_truncated_stream_error_by_message() {
        let err = io::Error::other("zstd stream did not finish");
        assert!(is_truncated_stream_error(&err));
    }

    #[test]
    fn detects_truncated_stream_error_by_kind() {
        let err = io::Error::new(io::ErrorKind::UnexpectedEof, "boom");
        assert!(is_truncated_stream_error(&err));
    }

    #[test]
    fn route_upload_detection_checks_all_media_types() {
        let empty_segment = segments::Model::default();
        assert!(!segment_has_any_upload(&empty_segment));
        assert!(!route_has_any_uploads(std::slice::from_ref(&empty_segment)));

        let qcam_segment = segments::Model {
            qcam_url: "http://example/qcamera.ts".to_string(),
            ..Default::default()
        };
        assert!(segment_has_any_upload(&qcam_segment));
        assert!(route_has_any_uploads(&[empty_segment, qcam_segment]));
    }

    #[test]
    fn capnp_user_bookmarks_and_buttons_emit_sorted_deduped_events() {
        let onroad_ns: u64 = 1_000_000_000_000;
        let mut buf = Vec::new();

        // 1. UserBookmark arriving 120ms into route BEFORE the first DeviceState frame
        {
            let mut msg = Builder::new_default();
            let mut ev = msg.init_root::<LogEvent::Builder>();
            ev.set_log_mono_time(onroad_ns + 120_000_000);
            ev.init_user_bookmark();
            capnp::serialize::write_message(&mut buf, &msg).unwrap();
        }
        // 2. DeviceState frame arriving at +500ms reporting startedMonoTime = onroad_ns
        {
            let mut msg = Builder::new_default();
            let mut ev = msg.init_root::<LogEvent::Builder>();
            ev.set_log_mono_time(onroad_ns + 500_000_000);
            let mut ds = ev.init_device_state();
            ds.set_started(true);
            ds.set_started_mono_time(onroad_ns);
            capnp::serialize::write_message(&mut buf, &msg).unwrap();
        }
        // 3. BookmarkButton followed 15ms later by feedbackd UserBookmark (should deduplicate)
        {
            let mut msg = Builder::new_default();
            let mut ev = msg.init_root::<LogEvent::Builder>();
            ev.set_log_mono_time(onroad_ns + 12_500_000_000);
            ev.init_bookmark_button();
            capnp::serialize::write_message(&mut buf, &msg).unwrap();
        }
        {
            let mut msg = Builder::new_default();
            let mut ev = msg.init_root::<LogEvent::Builder>();
            ev.set_log_mono_time(onroad_ns + 12_515_000_000);
            ev.init_user_bookmark();
            capnp::serialize::write_message(&mut buf, &msg).unwrap();
        }
        // 4. Standalone BookmarkButton (e.g. fork without feedbackd) at +30s
        {
            let mut msg = Builder::new_default();
            let mut ev = msg.init_root::<LogEvent::Builder>();
            ev.set_log_mono_time(onroad_ns + 30_000_000_000);
            ev.init_bookmark_button();
            capnp::serialize::write_message(&mut buf, &msg).unwrap();
        }

        let mut cursor = Cursor::new(buf);
        let mut parsed_onroad: Option<u64> = None;
        let mut first_mono: Option<u64> = None;
        let mut user_bms = Vec::new();
        let mut btn_bms = Vec::new();
        let mut events = vec![serde_json::json!({
            "type": "state",
            "time": onroad_ns + 5_000_000_000,
            "route_offset_millis": 5000,
            "data": { "state": "enabled", "enabled": true, "alertStatus": 0 }
        })];

        while let Ok(reader) = capnp::serialize::read_message(&mut cursor, ReaderOptions::default())
        {
            let ev = reader.get_root::<LogEvent::Reader>().unwrap();
            let ts = ev.get_log_mono_time();
            if first_mono.is_none() {
                first_mono = Some(ts);
            }
            match ev.which().unwrap() {
                LogEvent::DeviceState(Ok(ds)) if ds.get_started() => {
                    parsed_onroad = Some(ds.get_started_mono_time());
                }
                LogEvent::UserBookmark(_) => user_bms.push(ts),
                LogEvent::BookmarkButton(_) => btn_bms.push(ts),
                _ => {}
            }
        }

        merge_and_append_bookmarks(
            &mut events,
            &user_bms,
            &btn_bms,
            parsed_onroad,
            first_mono,
            0,
        );

        let types_and_offsets: Vec<(&str, u64)> = events
            .iter()
            .map(|e| {
                (
                    e["type"].as_str().unwrap(),
                    e["route_offset_millis"].as_u64().unwrap(),
                )
            })
            .collect();

        assert_eq!(
            types_and_offsets,
            vec![
                ("user_bookmark", 120),
                ("state", 5000),
                ("user_bookmark", 12515),
                ("user_bookmark", 30000),
            ]
        );
    }
}
