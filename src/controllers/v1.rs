use crate::loco_rs::prelude::*;
use axum::{
    extract::{Path, Query, State},
    http::{header, HeaderMap},
    routing::patch,
    Extension,
};
use hmac::{Hmac, KeyInit, Mac};
use jsonwebtoken::get_current_timestamp;
use reqwest::{Client, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::Sha256;
use std::{
    env,
    error::Error,
    sync::OnceLock,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use url::Url;

use super::v1_responses::*;
use crate::{
    common,
    middleware::{auth::MyJWT, jwt},
    models::{
        authorized_users::Model as AUM, device_msg_queues::DMQM, devices::DM, routes::RM,
        segments::SM, users::UM,
    },
};

// Alias for HMAC-SHA256
#[allow(dead_code)]
type HmacSha256 = Hmac<Sha256>;

fn env_nonempty(key: &str) -> Option<String> {
    match env::var(key) {
        Ok(v) if !v.trim().is_empty() => Some(v),
        _ => None,
    }
}

fn upload_base_url() -> String {
    // If you're proxying API traffic via something with short request timeouts (e.g. Cloudflare),
    // large PUT uploads to `/connectincoming/...` can get cut off mid-body. In that case, point
    // `UPLOAD_ENDPOINT` at a DNS-only (non-proxied) origin hostname for uploads.
    let base = env_nonempty("UPLOAD_ENDPOINT")
        .or_else(|| env_nonempty("API_ENDPOINT"))
        .expect("API_ENDPOINT env variable not set or is empty");

    base.trim_end_matches('/').to_string()
}

fn parse_endpoint_url(endpoint: &str) -> Option<Url> {
    let endpoint = endpoint.trim();
    if endpoint.is_empty() {
        return None;
    }

    Url::parse(endpoint)
        .ok()
        .or_else(|| Url::parse(&format!("https://{endpoint}")).ok())
}

fn rewrite_url_origin(url: &str, target: &Url) -> String {
    let mut parsed = match Url::parse(url) {
        Ok(u) => u,
        Err(_) => return url.to_string(),
    };

    let _ = parsed.set_scheme(target.scheme());
    let _ = parsed.set_host(target.host_str());
    let _ = parsed.set_port(target.port());

    parsed.to_string()
}

struct FrontendRewriteConfig {
    frontend_endpoint: Option<String>,
    frontend_api_origin: Option<Url>,
}

fn frontend_rewrite_config() -> &'static FrontendRewriteConfig {
    static CONFIG: OnceLock<FrontendRewriteConfig> = OnceLock::new();
    CONFIG.get_or_init(|| FrontendRewriteConfig {
        frontend_endpoint: env_nonempty("FRONTEND_ENDPOINT"),
        frontend_api_origin: env_nonempty("FRONTEND_API_ENDPOINT")
            .and_then(|endpoint| parse_endpoint_url(&endpoint)),
    })
}

fn should_rewrite_to_frontend(headers: &HeaderMap) -> bool {
    let config = frontend_rewrite_config();
    let referer = headers
        .get(header::REFERER)
        .and_then(|value| value.to_str().ok());
    match (referer, config.frontend_endpoint.as_deref()) {
        (Some(referer), Some(frontend_endpoint)) => {
            referer.starts_with(frontend_endpoint.trim_end_matches('/'))
        }
        _ => false,
    }
}

fn frontend_api_origin_for_request(headers: &HeaderMap) -> Option<&'static Url> {
    if should_rewrite_to_frontend(headers) {
        frontend_rewrite_config().frontend_api_origin.as_ref()
    } else {
        None
    }
}

#[derive(Deserialize)]
struct UploadUrlQuery {
    path: String,
    expiry_days: Option<i32>,
}

// Structure for handling multiple upload paths
#[derive(Deserialize)]
struct UploadUrlsQuery {
    paths: Vec<String>, // Corrected to Vec<String> to handle multiple paths
    expiry_days: Option<i32>,
}

// Implementing the trait for expiry day validation
trait ExpiryValidation {
    fn validate_expiry(&mut self);
}

impl ExpiryValidation for UploadUrlQuery {
    fn validate_expiry(&mut self) {
        match self.expiry_days {
            Some(days) => {
                if !(1..=30).contains(&days) {
                    self.expiry_days = Some(30);
                }
            }
            None => {
                self.expiry_days = Some(1);
            }
        }
    }
}

impl ExpiryValidation for UploadUrlsQuery {
    fn validate_expiry(&mut self) {
        match self.expiry_days {
            Some(days) => {
                if !(1..=30).contains(&days) {
                    self.expiry_days = Some(30);
                }
            }
            None => {
                self.expiry_days = Some(1);
            }
        }
    }
}

#[derive(Serialize)]
struct UrlResponse {
    url: String,
}

#[derive(Serialize)]
struct GenericResponse {
    success: bool,
    message: String,
}

/// Verifies the caller is permitted to access a route: public routes are open to
/// authenticated callers, while private routes require superuser, device ownership/share,
/// or matching device identity.
async fn authorize_route_access(
    auth: &MyJWT,
    db: &DatabaseConnection,
    fullname: &str,
) -> std::result::Result<(), (StatusCode, &'static str)> {
    if RM::is_public(db, fullname).await.unwrap_or(false) {
        return Ok(());
    }
    let dongle_id = fullname.split_once('|').map(|(d, _)| d).unwrap_or(fullname);
    if let Some(ref user_model) = auth.user_model {
        if user_model.superuser
            || DM::ensure_user_device(db, user_model.id, dongle_id)
                .await
                .is_ok()
        {
            return Ok(());
        }
        return Err((StatusCode::FORBIDDEN, "Not authorized for this route"));
    }
    if let Some(ref device_model) = auth.device_model {
        if device_model.dongle_id == dongle_id {
            return Ok(());
        }
        return Err((StatusCode::FORBIDDEN, "Device mismatch"));
    }
    Err((StatusCode::UNAUTHORIZED, "Unauthorized"))
}

/// Verifies the caller is permitted to access or mutate a device: a device JWT must
/// match `dongle_id`, while user JWTs require ownership/authorization (or superuser).
async fn authorize_device_access(
    auth: &MyJWT,
    db: &DatabaseConnection,
    dongle_id: &str,
) -> std::result::Result<DM, (StatusCode, &'static str)> {
    if let Some(ref device_model) = auth.device_model {
        if device_model.dongle_id != dongle_id {
            return Err((StatusCode::FORBIDDEN, "Device mismatch"));
        }
        return Ok(device_model.clone());
    }
    if let Some(ref user_model) = auth.user_model {
        if user_model.superuser {
            return DM::find_device(db, dongle_id)
                .await
                .map_err(|_| (StatusCode::NOT_FOUND, "Device not found"));
        }
        return DM::ensure_user_device(db, user_model.id, dongle_id)
            .await
            .map_err(|_| (StatusCode::FORBIDDEN, "Not authorized for this device"));
    }
    Err((StatusCode::UNAUTHORIZED, "Unauthorized"))
}

pub async fn get_route_files(
    auth: MyJWT,
    State(ctx): State<AppContext>,
    Path(route_id): Path<String>,
    Extension(client): Extension<Client>,
) -> impl IntoResponse {
    if let Err(err_resp) = authorize_route_access(&auth, &ctx.db, &route_id).await {
        return Ok(err_resp.into_response());
    }

    let dongle_id = route_id
        .split_once('|')
        .map(|(d, _)| d)
        .unwrap_or(&route_id);
    let jwt_secret = ctx.config.get_jwt_config()?;
    if let Ok(token) = jwt::JWT::new(&jwt_secret.secret).generate_scoped_token(
        &(3600 * 24_u64),
        auth.claims.identity.clone(),
        format!("media:{dongle_id}"),
    ) {
        let response = get_links_for_route(&route_id, &client, &token).await;
        match response {
            Ok((_status, body)) => format::json(body),
            Err(_) => unauthorized("err"),
        }
    } else {
        unauthorized("err")
    }
}

// Generic camera stream generator
async fn get_camera_stream<F>(
    auth: MyJWT,
    State(ctx): State<AppContext>,
    Path(canonical_route_name): Path<String>,
    mut url_and_duration: F,
    url_field: &'static str,
) -> Result<Response>
where
    F: FnMut(&mut SM) -> Option<(String, f64)> + Send,
{
    if let Err(err_resp) = authorize_route_access(&auth, &ctx.db, &canonical_route_name).await {
        return Ok(err_resp.into_response());
    }
    let mut segment_models = SM::find_segments_by_route(&ctx.db, &canonical_route_name).await?;
    segment_models.retain(|segment| match url_field {
        "qcam_url" => !segment.qcam_url.is_empty(),
        "fcam_url" => !segment.fcam_url.is_empty(),
        "dcam_url" => !segment.dcam_url.is_empty(),
        "ecam_url" => !segment.ecam_url.is_empty(),
        _ => false,
    });
    segment_models.sort_by_key(|a| a.number);
    let exp = 3600 * 24_u64;
    let dongle_id = canonical_route_name
        .split_once('|')
        .map(|(d, _)| d)
        .unwrap_or(&canonical_route_name);
    let jwt_secret = ctx.config.get_jwt_config()?;
    let token = jwt::JWT::new(&jwt_secret.secret)
        .generate_scoped_token(
            &exp,
            auth.claims.identity.clone(),
            format!("media:{dongle_id}"),
        )
        .unwrap_or_default();

    let mut response = String::new();
    response.push_str("#EXTM3U\n");
    response.push_str("#EXT-X-VERSION:3\n");
    response.push_str("#EXT-X-TARGETDURATION:61\n");
    response.push_str("#EXT-X-MEDIA-SEQUENCE:0\n");
    response.push_str("#EXT-X-PLAYLIST-TYPE:VOD\n");

    let mut prev_seg_number = 0;
    for segment in segment_models.iter_mut() {
        if prev_seg_number < segment.number {
            response.push_str("#EXT-X-DISCONTINUITY\n");
            prev_seg_number = segment.number;
        }
        if let Some((url, duration)) = url_and_duration(segment) {
            let url = format!("{}?exp={}&sig={}", url, exp, token);
            response.push_str(&format!("#EXTINF:{},{}\n", duration, segment.number));
            response.push_str(&format!("{}\n", url));
        }
        prev_seg_number += 1;
    }
    response.push_str("#EXT-X-ENDLIST\n");
    Ok((
        [(header::CONTENT_TYPE, "application/vnd.apple.mpegurl")],
        response,
    )
        .into_response())
}

// Wrappers for each camera type
async fn get_qcam_stream(
    auth: MyJWT,
    State(ctx): State<AppContext>,
    headers: HeaderMap,
    Path(canonical_route_name): Path<String>,
) -> Result<Response> {
    let frontend_api_origin = frontend_api_origin_for_request(&headers);

    get_camera_stream(
        auth,
        State(ctx),
        Path(canonical_route_name),
        |seg: &mut SM| {
            if !seg.qcam_url.is_empty() {
                let mut url = seg.qcam_url.clone();
                if let Some(origin) = frontend_api_origin {
                    url = rewrite_url_origin(&url, origin);
                }
                Some((url, seg.qcam_duration as f64))
            } else {
                None
            }
        },
        "qcam_url",
    )
    .await
}

async fn get_share_signature(
    auth: MyJWT,
    State(ctx): State<AppContext>,
    Path(fullname): Path<String>,
) -> Result<impl IntoResponse, (StatusCode, &'static str)> {
    authorize_route_access(&auth, &ctx.db, &fullname).await?;
    let dongle_id = fullname
        .split_once('|')
        .map(|(d, _)| d)
        .unwrap_or(&fullname);
    let jwt_secret = ctx
        .config
        .get_jwt_config()
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "Failed to get secret"))?;
    let token = jwt::JWT::new(&jwt_secret.secret)
        .generate_scoped_token(
            &(3600 * 24_u64),
            auth.claims.identity.clone(),
            format!("media:{dongle_id}"),
        )
        .map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "failed to generate token",
            )
        })?;

    let response = ShareSignatureResponse {
        exp: (get_current_timestamp() + (3600 * 24_u64)).to_string(),
        sig: token,
    };
    Ok(format::json(response))
}

async fn get_links_for_route(
    route_id: &str,
    client: &Client,
    jwt: &str,
) -> Result<(StatusCode, FilesResponse), Box<dyn Error>> {
    let key = common::mkv_helpers::list_keys_starting_with(&route_id.replace("|", "_"));
    // Fetch data from the URL
    let response = client.get(&key).send().await?;
    let code = response.status();
    // Parse the JSON response
    let data: Value = response.json().await?;
    // Ensure "keys" is an array and handle potential errors
    let keys = data["keys"].as_array();
    // Process keys to construct URLs
    let mut urls = Vec::new();

    if let Some(keys) = keys {
        keys.iter()
            .filter_map(|key| key.as_str())
            .for_each(|key_str| {
                if let [prefix, route] = key_str.split('_').collect::<Vec<_>>()[..] {
                    urls.push(format!(
                        "{}/connectdata{}/{}?sig={}",
                        env::var("API_ENDPOINT").expect("API_ENDPOINT env variable not set"),
                        prefix,
                        transform_route_string(route),
                        jwt
                    ));
                }
            });
    }

    // Assuming sort_keys_to_response is an async function that takes a Vec<String> and returns a FilesResponse
    let response_json = sort_keys_to_response(urls).await;

    Ok((code, response_json))
}

async fn sort_keys_to_response(keys: Vec<String>) -> FilesResponse {
    let mut cameras = vec![];
    let mut dcameras = vec![];
    let mut logs = vec![];
    let mut qlogs = vec![];
    let mut qcameras = vec![];
    let mut ecameras = vec![];

    for key in keys {
        if key.contains("fcamera.hevc") {
            cameras.push(key);
            continue;
        } else if key.contains("dcamera.hevc") {
            dcameras.push(key);
            continue;
        } else if key.contains("qcamera.ts") {
            qcameras.push(key);
            continue;
        } else if key.contains("ecameras.hevc") {
            ecameras.push(key);
            continue;
        } else if key.contains("qlog") {
            qlogs.push(key);
            continue;
        } else if key.contains("rlog") {
            logs.push(key);
            continue;
        }
    }
    FilesResponse {
        cameras,
        dcameras,
        logs,
        qlogs,
        qcameras,
        ecameras,
    }
}

async fn get_upload_url(
    auth: MyJWT,
    State(ctx): State<AppContext>,
    Path(dongle_id): Path<String>,
    Query(mut params): Query<UploadUrlQuery>,
) -> impl IntoResponse {
    let device_model = if let Some(device_model) = auth.device_model {
        device_model
    } else if let Some(user_model) = auth.user_model {
        if user_model.superuser {
            DM::find_device(&ctx.db, &dongle_id)
                .await
                .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "no device model"))?
        } else {
            DM::ensure_user_device(&ctx.db, user_model.id, &dongle_id)
                .await
                .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "no device model"))?
        }
    } else {
        return Err((StatusCode::INTERNAL_SERVER_ERROR, "no device or user model"));
    };

    if !device_model.uploads_allowed {
        return Err((StatusCode::FORBIDDEN, "Uploads ignored"));
    }
    if device_model.dongle_id != dongle_id {
        return Err((StatusCode::BAD_REQUEST, "dongle_id does not match identity"));
    }

    let upload_url = format!(
        "{}/connectincoming/{}/{}",
        upload_base_url(),
        device_model.dongle_id,
        transform_route_string(&params.path)
    );

    tracing::info!("Device will upload to {upload_url}");
    // curl http://host/v1.4/ccfab3437bea5257/upload_url/?path=2019-06-06--11-30-31--9/fcamera.hevc&expiry_days=1
    // Assuming default expiry is 1 day if not specified
    params.validate_expiry();

    let jwt_secret = ctx
        .config
        .get_jwt_config()
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "Failed to get secrete"))?;
    let token = jwt::JWT::new(&jwt_secret.secret)
        .generate_scoped_token(
            &(3600 * 24_u64),
            device_model.dongle_id.clone(),
            format!("upload:{}", device_model.dongle_id),
        )
        .map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "failed to generate token",
            )
        })?;

    Ok(Json(json!({
        "url": upload_url,
        "headers": {"Content-Type": "application/octet-stream",
                    "Authorization": format!("JWT {}", token)},
    })))
}

async fn upload_urls_handler(
    auth: MyJWT,
    State(ctx): State<AppContext>,
    Path(dongle_id): Path<String>,
    Json(mut data): Json<UploadUrlsQuery>,
) -> impl IntoResponse {
    let device_model = if let Some(device_model) = auth.device_model {
        device_model
    } else if let Some(user_model) = auth.user_model {
        if user_model.superuser {
            DM::find_device(&ctx.db, &dongle_id)
                .await
                .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "no device model"))?
        } else {
            DM::ensure_user_device(&ctx.db, user_model.id, &dongle_id)
                .await
                .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "no device model"))?
        }
    } else {
        return Err((StatusCode::INTERNAL_SERVER_ERROR, "no device or user model"));
    };

    if !device_model.uploads_allowed {
        return Err((StatusCode::FORBIDDEN, "Uploads ignored"));
    }
    if device_model.dongle_id != dongle_id {
        return Err((StatusCode::BAD_REQUEST, "dongle_id does not match identity"));
    }

    let jwt_secret = ctx
        .config
        .get_jwt_config()
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "Failed to get secrete"))?;
    let token = jwt::JWT::new(&jwt_secret.secret)
        .generate_scoped_token(
            &(3600 * 24_u64),
            device_model.dongle_id.clone(),
            format!("upload:{}", device_model.dongle_id),
        )
        .map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "failed to generate token",
            )
        })?;

    data.validate_expiry();

    let urls: Vec<UrlResponse> = data
        .paths
        .iter()
        .map(|path: &String| UrlResponse {
            url: format!(
                "{}/connectincoming/{dongle_id}/{}?sig={token}",
                upload_base_url(),
                transform_route_string(path),
            ),
        })
        .collect::<Vec<_>>();
    Ok(format::json(urls))
}

fn transform_route_string(input_string: &str) -> String {
    use crate::common::re::*;
    let segment_file_regex_string =
        format!(r"^({ROUTE_NAME})--({NUMBER})(?:--|/)({ALLOWED_FILENAME}$)");
    let boot_file_regex_string = format!(r"^boot/({ROUTE_NAME}).(?:bz2|zst)$");
    let crash_file_regex_string = format!(r"^crash/({ROUTE_NAME})_([0-9a-f]{{8}})_(.+)$");
    // example input_string = 2024-03-02--19-02-46--0--rlog.bz2 or 2024-03-02--19-02-46--0/rlog
    // converts to =          2024-03-02--19-02-46/0/rlog.bz2
    let re_drive_log = regex::Regex::new(&segment_file_regex_string).unwrap();
    // or for openpilot version 0.9.7+ the new format is 0000008c--8a84371aea--0/rlog.bz2
    // the crash log format is crash/0000008c--8a84371aea_<8 digit hex serial>__<crash name>
    let re_crash_log = regex::Regex::new(&crash_file_regex_string).unwrap();
    let re_boot_log = regex::Regex::new(&boot_file_regex_string).unwrap();
    if let Some(caps) = re_drive_log.captures(input_string) {
        format!(
            "{}/{}/{}",
            &caps[1], // DateTime or monotonic--uid
            &caps[2], // Segment number
            &caps[3]  // File name
        )
    } else if let Some(caps) = re_crash_log.captures(input_string) {
        format!(
            "crash/{}/{}/{}",
            &caps[1], // ID
            &caps[2], // commit
            &caps[3]  // name
        )
    } else if re_boot_log.is_match(input_string) {
        input_string.to_owned()
    } else {
        tracing::error!("Got Invalid input string: {input_string}");
        "Invalid".to_string()
    }
}

async fn unpair(
    auth: MyJWT,
    State(ctx): State<AppContext>,
    Path(dongle_id): Path<String>,
) -> Result<Response> {
    if let Some(user_model) = auth.user_model {
        let device_model = if !user_model.superuser {
            DM::ensure_user_device(&ctx.db, user_model.id, &dongle_id).await? // Returns error if not found
        } else {
            DM::find_device(&ctx.db, &dongle_id).await?
        };
        let mut active_device_model = device_model.into_active_model();
        active_device_model.owner_id = ActiveValue::Set(None);
        active_device_model.update(&ctx.db).await?;
        format::json(UnPairResponse { success: true })
    } else {
        format::json(UnPairResponse { success: false })
    }
}

async fn device_info(
    auth: MyJWT,
    State(ctx): State<AppContext>,
    Path(dongle_id): Path<String>,
) -> Result<Response> {
    let device = match authorize_device_access(&auth, &ctx.db, &dongle_id).await {
        Ok(d) => d,
        Err(err_resp) => return Ok(err_resp.into_response()),
    };

    format::json(DeviceInfoResponse {
        dongle_id: device.dongle_id,
        alias: device.alias,
        serial: device.serial,
        last_athena_ping: device.last_athena_ping,
        ignore_uploads: !device.uploads_allowed,
        is_paired: device.owner_id.is_some(),
        public_key: device.public_key,
        prime: device.prime,
        prime_type: device.prime_type,
        trial_claimed: true,
        device_type: device.device_type,
        sim_id: device.sim_id,
        ..Default::default()
    })
}

async fn device_location(
    auth: MyJWT,
    State(ctx): State<AppContext>,
    Path(dongle_id): Path<String>,
) -> Result<Response> {
    if let Some(user_model) = auth.user_model {
        if !user_model.superuser {
            DM::ensure_user_device(&ctx.db, user_model.id, &dongle_id).await?; // Returns error if not found
        }
        // get most recent route with gps
        let (lat, lng, time) = RM::find_latest_pos(&ctx.db, &dongle_id).await?;
        let response = DeviceLocationResponse {
            dongle_id,
            lat,
            lng,
            time,
            ..Default::default()
        };

        format::json(response)
    } else {
        crate::loco_rs::controller::bad_request("Devices can't do this")
    }
}

// post /devices/:dongle_id/firehose
//         fetch(`https://api.konik.ai/v1/devices/${dongle_id}/firehose`, {
//           method: 'POST',
//           headers: { 'Content-Type': 'application/json' },
//           credentials: 'include',
//           body: JSON.stringify({ firehose: newFirehose })
//         })
#[derive(Serialize, Deserialize, Debug)]
struct FirehoseRequest {
    firehose: bool,
}

async fn set_firehose(
    auth: MyJWT,
    State(ctx): State<AppContext>,
    Path(dongle_id): Path<String>,
    Json(data): Json<FirehoseRequest>,
) -> Result<Response> {
    if let Some(user_model) = auth.user_model {
        if !user_model.superuser {
            DM::ensure_user_device(&ctx.db, user_model.id, &dongle_id).await?; // just error if not found
        }
    } else {
        return crate::loco_rs::controller::bad_request("devices can't do this");
    }

    let device_model = DM::find_device(&ctx.db, &dongle_id).await?;
    if device_model.dongle_id != dongle_id {
        return crate::loco_rs::controller::unauthorized(
            "device does not match dongle_id in request",
        );
    }

    let mut active_device_model = device_model.into_active_model();
    active_device_model.firehose = ActiveValue::Set(data.firehose);
    active_device_model.update(&ctx.db).await?;

    format::json(GenericResponse {
        success: true,
        message: format!("Firehose set to {}", data.firehose),
    })
}

async fn device_stats(
    auth: MyJWT,
    State(ctx): State<AppContext>,
    Path(dongle_id): Path<String>,
) -> Result<Response> {
    if let Some(user_model) = auth.user_model {
        if !user_model.superuser {
            DM::ensure_user_device(&ctx.db, user_model.id, &dongle_id).await?; // Returns error if not found
        }
    } else if auth.device_model.unwrap().dongle_id != dongle_id {
        return crate::loco_rs::controller::bad_request(
            "identity does not match dongle_id in request",
        );
    }
    // Get the current time in milliseconds since the UNIX epoch
    let utc_time_now_millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64;

    // Calculate the start of the week (7 days ago)
    let one_week_ago_millis =
        utc_time_now_millis - Duration::from_secs(7 * 24 * 60 * 60).as_millis() as i64;

    // Get total stats
    let (total_length, route_count, total_millis) = RM::total_length_count_and_time_filtered(
        &ctx.db, &dongle_id, None, // No time filter for total stats
        None,
    )
    .await?;

    // Get stats for the past week
    let (week_length, week_count, week_millis) = RM::total_length_count_and_time_filtered(
        &ctx.db,
        &dongle_id,
        Some(one_week_ago_millis), // From one week ago
        Some(utc_time_now_millis), // To now
    )
    .await?;

    let ret = DeviceStatsResponse {
        all: DeviceStats {
            distance: total_length,
            routes: route_count,
            minutes: (total_millis / (1000 * 60)) as i32,
        },
        week: DeviceStats {
            distance: week_length,
            routes: week_count,
            minutes: (week_millis / (1000 * 60)) as i32,
        },
    };

    format::json(ret)
}

async fn device_users(
    auth: MyJWT,
    State(ctx): State<AppContext>,
    Path(dongle_id): Path<String>,
) -> Result<Response> {
    let Some(user_model) = auth.user_model else {
        return crate::loco_rs::controller::unauthorized("Unauthorized");
    };

    let device_model = if user_model.superuser {
        DM::find_device(&ctx.db, &dongle_id).await?
    } else {
        DM::ensure_user_device(&ctx.db, user_model.id, &dongle_id).await?
    };

    let mut users = vec![];

    if let Some(owner_id) = device_model.owner_id {
        if let Ok(owner) = UM::find_by_id(&ctx.db, owner_id).await {
            users.push(DeviceUser {
                email: owner.email.unwrap_or(owner.name),
                permission: "owner".to_string(),
            });
        }
    }

    let shared_rows = crate::models::authorized_users::Entity::find()
        .filter(crate::models::authorized_users::Column::DeviceDongleId.eq(dongle_id.clone()))
        .all(&ctx.db)
        .await?;

    for row in shared_rows {
        if let Ok(shared_user) = UM::find_by_id(&ctx.db, row.user_id).await {
            users.push(DeviceUser {
                email: shared_user.email.unwrap_or(shared_user.name),
                permission: row.access_level,
            });
        }
    }

    format::json(users)
}

#[derive(Serialize, Deserialize, Default, Debug, Clone)]
struct DeviceShareRequest {
    email: String,
}

async fn add_user(
    auth: MyJWT,
    State(ctx): State<AppContext>,
    Path(dongle_id): Path<String>,
    Json(data): Json<DeviceShareRequest>,
) -> Result<Response> {
    let Some(user_model) = auth.user_model else {
        return crate::loco_rs::controller::unauthorized("Unauthorized");
    };

    let device_model = DM::find_device(&ctx.db, &dongle_id).await?;
    if !user_model.superuser && device_model.owner_id != Some(user_model.id) {
        return crate::loco_rs::controller::unauthorized("Only device owners can share devices");
    }

    let email = data.email.trim();
    let target_user = match UM::find_by_email(&ctx.db, email).await {
        Ok(user) => user,
        Err(_) => match UM::find_by_name(&ctx.db, email).await {
            Ok(user) => user,
            Err(_) => {
                return format::json(serde_json::json!({
                    "error": true,
                    "description": "User not found. They must have an account first."
                }));
            }
        },
    };
    if device_model.owner_id == Some(target_user.id) {
        return format::json(GenericResponse {
            success: true,
            message: "User already has owner access".to_string(),
        });
    }

    let params = crate::models::authorized_users::AuthorizeParams {
        user_id: target_user.id,
        device_dongle_id: dongle_id,
    };

    let already_authorized = AUM::is_user_authorized(&ctx.db, &params).await;
    if !already_authorized {
        AUM::add_authorization(&ctx.db, &params).await?;
    }

    format::json(GenericResponse {
        success: true,
        message: "Device shared successfully".to_string(),
    })
}

async fn del_user(
    auth: MyJWT,
    State(ctx): State<AppContext>,
    Path(dongle_id): Path<String>,
    Json(data): Json<DeviceShareRequest>,
) -> Result<Response> {
    let Some(user_model) = auth.user_model else {
        return crate::loco_rs::controller::unauthorized("Unauthorized");
    };

    let device_model = DM::find_device(&ctx.db, &dongle_id).await?;
    if !user_model.superuser && device_model.owner_id != Some(user_model.id) {
        return crate::loco_rs::controller::unauthorized("Only device owners can unshare devices");
    }

    let target_user = UM::find_by_email(&ctx.db, data.email.trim()).await?;
    let params = crate::models::authorized_users::AuthorizeParams {
        user_id: target_user.id,
        device_dongle_id: dongle_id,
    };

    AUM::remove_authorization(&ctx.db, &params).await?;

    format::json(GenericResponse {
        success: true,
        message: "Device unshared successfully".to_string(),
    })
}

#[derive(Serialize, Deserialize, Debug)]
struct DeviceSegmentQuery {
    end: Option<i64>,
    start: Option<i64>,
    limit: Option<u64>,
    offset: Option<u64>,
    route_str: Option<String>,
}

async fn route_segment(
    auth: MyJWT,
    State(ctx): State<AppContext>,
    Path(dongle_id): Path<String>,
    headers: HeaderMap,
    Query(params): Query<DeviceSegmentQuery>,
) -> Result<Response> {
    if let Some(user_model) = auth.user_model {
        if !user_model.superuser {
            DM::ensure_user_device(&ctx.db, user_model.id, &dongle_id).await?; // just error if not found
        }
    } else {
        return crate::loco_rs::controller::bad_request("devices can't do this");
    }

    let mut route_models = if let Some(route_str) = params.route_str {
        let route_model = RM::find_route(&ctx.db, &route_str).await?;
        if route_model.device_dongle_id != dongle_id {
            return crate::loco_rs::controller::unauthorized("route does not belong to device");
        }
        vec![route_model]
    } else {
        RM::find_time_filtered_device_routes(
            &ctx.db,
            &dongle_id,
            params.start,
            params.end,
            params.limit,
            params.offset,
        )
        .await?
    };

    route_models.retain(|route| route.maxqlog != -1); // exclude ones wher the qlog is missing

    let exp = 3600 * 24_u64;
    let jwt_secret = ctx.config.get_jwt_config()?;
    let token = jwt::JWT::new(&jwt_secret.secret)
        .generate_scoped_token(
            &exp,
            auth.claims.identity.clone(),
            format!("media:{dongle_id}"),
        )
        .unwrap_or_default();
    let frontend_api_origin = frontend_api_origin_for_request(&headers);

    for route in route_models.iter_mut() {
        route.share_sig = token.clone();
        route.share_exp = exp.to_string();
        if let Some(origin) = frontend_api_origin {
            route.url = rewrite_url_origin(&route.url, origin);
        }
    }

    format::json(route_models)
}

async fn route_info(
    auth: MyJWT,
    State(ctx): State<AppContext>,
    Path(fullname): Path<String>,
) -> Result<Response> {
    if let Err(err_resp) = authorize_route_access(&auth, &ctx.db, &fullname).await {
        return Ok(err_resp.into_response());
    }
    let route_model = RM::find_route(&ctx.db, &fullname).await?;
    format::json(route_model)
}

async fn patch_route(
    auth: MyJWT,
    State(ctx): State<AppContext>,
    Path(fullname): Path<String>,
    Json(patch): Json<RoutePatch>,
) -> Result<Response> {
    let dongle_id = fullname
        .split_once('|')
        .map(|(d, _)| d)
        .unwrap_or(&fullname);
    if let Err(err_resp) = authorize_device_access(&auth, &ctx.db, dongle_id).await {
        return Ok(err_resp.into_response());
    }
    let route_model = RM::find_route(&ctx.db, &fullname).await?;
    if route_model.device_dongle_id != dongle_id {
        if let Err(err_resp) =
            authorize_device_access(&auth, &ctx.db, &route_model.device_dongle_id).await
        {
            return Ok(err_resp.into_response());
        }
    }
    let mut active_route_model = route_model.into_active_model();
    if let Some(is_public) = patch.is_public {
        active_route_model.is_public = ActiveValue::Set(is_public);
    }
    let model = active_route_model.update(&ctx.db).await?;
    format::json(model)
}

async fn preserved_routes(
    // TODO
    auth: MyJWT,
    State(ctx): State<AppContext>,
    Path(dongle_id): Path<String>,
) -> Result<Response> {
    if let Err(err_resp) = authorize_device_access(&auth, &ctx.db, &dongle_id).await {
        return Ok(err_resp.into_response());
    }
    let route_models = RM::find_device_routes(&ctx.db, &dongle_id).await?;
    format::json(route_models)
}

async fn get_my_devices(
    auth: MyJWT,
    State(ctx): State<AppContext>,
) -> Result<impl IntoResponse, (StatusCode, &'static str)> {
    // TODO: implement authorized devices!

    let user_model = auth.user_model.ok_or((StatusCode::BAD_REQUEST, ""))?;
    let device_models = if user_model.superuser {
        DM::find_all_devices(&ctx.db).await
    } else {
        DM::find_user_devices(&ctx.db, user_model.id).await
    };
    let mut devices = vec![];
    for device_model in device_models {
        let device = DeviceResponse {
            alias: device_model.alias,
            device_type: device_model.device_type,
            dongle_id: device_model.dongle_id,
            ignore_uploads: !device_model.uploads_allowed, // flip this
            is_owner: (device_model.owner_id == Some(user_model.id)),
            is_paired: device_model.owner_id.is_some(),
            last_athena_ping: device_model.last_athena_ping,
            prime: true,
            prime_type: 4,
            public_key: device_model.public_key,
            serial: device_model.serial,
            sim_id: device_model.sim_id,
            trial_claimed: true,
            online: device_model.online,
            ..Default::default()
        };
        devices.push(device);
    }

    Ok(format::json(devices))
}

async fn get_me(auth: MyJWT, State(ctx): State<AppContext>) -> Result<Response> {
    let user_model = UM::find_by_identity(&ctx.db, &auth.claims.identity).await?;
    let identity = String::from(user_model.identity);
    format::json(MeResponse {
        email: user_model.email,
        id: identity.clone(),
        user_id: identity,
        regdate: user_model.created_at.and_utc().timestamp(),
        points: user_model.points,
        superuser: user_model.superuser,
        username: user_model.name, // TODO change the usermode names to match comma api to simplify this
    })
}

async fn get_me_jwt(auth: MyJWT, State(ctx): State<AppContext>) -> Result<Response> {
    let jwt_secret = ctx.config.get_jwt_config()?;
    let token = jwt::JWT::new(&jwt_secret.secret)
        .generate_token(&(3600 * 24_u64), auth.claims.identity.clone())
        .map_err(|_e| crate::loco_rs::Error::Message("Failed to generate JWT token".to_string()))?;

    format::json(GenericResponse {
        success: true,
        message: token,
    })
}

#[derive(Serialize, Deserialize, Default, Debug, Clone)]
struct AliasJson {
    alias: String,
}

async fn update_device_alias(
    auth: MyJWT,
    State(ctx): State<AppContext>,
    Path(dongle_id): Path<String>,
    Json(alias): Json<AliasJson>,
) -> impl IntoResponse {
    if auth.user_model.is_none() {
        return Ok((StatusCode::UNAUTHORIZED, "Unauthorized").into_response());
    }

    let user_model = auth.user_model.unwrap();
    let device_model = if user_model.superuser {
        DM::find_device(&ctx.db, &dongle_id).await?
    } else {
        DM::ensure_user_device(&ctx.db, user_model.id, &dongle_id).await?
    };

    let mut active_device_model = device_model.into_active_model();
    active_device_model.alias = ActiveValue::Set(alias.alias);
    active_device_model.update(&ctx.db).await?;
    let device_model = DM::find_device(&ctx.db, &dongle_id).await?;
    format::json(DeviceInfoResponse {
        dongle_id: device_model.dongle_id,
        alias: device_model.alias,
        serial: device_model.serial,
        last_athena_ping: device_model.last_athena_ping,
        ignore_uploads: !device_model.uploads_allowed,
        is_paired: device_model.owner_id.is_some(),
        public_key: device_model.public_key,
        prime: device_model.prime,
        prime_type: device_model.prime_type,
        device_type: device_model.device_type,
        sim_id: device_model.sim_id,
        ..Default::default()
    })
}

#[derive(Serialize, Deserialize, Default, Debug, Clone)]
struct Destination {
    latitude: f64,
    longitude: f64,
    place_details: String,
    place_name: String,
}

async fn set_destination(
    auth: MyJWT,
    State(ctx): State<AppContext>,
    Path(dongle_id): Path<String>,
    Json(destination): Json<Destination>,
    //axum::Extension(connection_manager): axum::Extension<std::sync::Arc<crate::controllers::ws::ConnectionManager>>
) -> impl IntoResponse {
    use crate::controllers::ws::JsonRpcRequest;

    let device_model = match authorize_device_access(&auth, &ctx.db, &dongle_id).await {
        Ok(d) => d,
        Err(err_resp) => return Ok(err_resp.into_response()),
    };
    let mut active_device = device_model.into_active_model();

    let msg = JsonRpcRequest {
        method: "setNavDestination".to_string(),
        params: Some(serde_json::to_value(destination.clone())?),
        ..Default::default()
    };
    DMQM::insert_msg(&ctx.db, &dongle_id, msg).await?;

    // Deserialize the current locations
    let mut locations: Vec<SavedLocation> =
        if let Some(locations_json) = active_device.locations.as_ref() {
            serde_json::from_value(locations_json.clone()).unwrap_or_default()
        } else {
            Vec::new()
        };

    // Clear next flag from all existing locations before setting the new one
    for loc in locations.iter_mut() {
        loc.next = false;
    }

    // Check if the label exists and update, otherwise add the new location
    let mut location_found = false;
    for loc in locations.iter_mut() {
        if loc.label == Some(destination.place_name.clone()) {
            loc.place_name = destination.place_name.clone();
            loc.place_details = destination.place_details.clone();
            loc.latitude = destination.latitude;
            loc.longitude = destination.longitude;
            loc.modified = chrono::Utc::now().timestamp_millis().to_string();
            loc.next = true;
            location_found = true;
            break;
        }
    }

    if !location_found {
        // Create a new SavedLocation entry
        let new_location = SavedLocation {
            id: uuid::Uuid::new_v4(),
            dongle_id: dongle_id.clone(),
            place_name: destination.place_name.clone(),
            place_details: destination.place_details,
            latitude: destination.latitude,
            longitude: destination.longitude,
            save_type: "recent".to_string(),
            label: Some(destination.place_name),
            modified: chrono::Utc::now().timestamp_millis().to_string(),
            next: true,
        };
        locations.push(new_location);
    }
    // Serialize the updated locations back to JSON
    active_device.locations = ActiveValue::Set(Some(serde_json::to_value(locations)?));

    // Update the device model in the database
    let response = match active_device.update(&ctx.db).await {
        Ok(_) => serde_json::json!({
            "success": true,
            "dongle_id": dongle_id,
            "saved_next": true,
        }), // Respond with success
        Err(e) => {
            tracing::error!("Failed to update device locations. DB Error {}", e);
            serde_json::json!({
                //"success": false,
                "error": true,
                //"dongle_id": dongle_id,
                //"saved_next": false
            })
        }
    };

    format::json(response)
}

async fn get_next_destination(
    auth: MyJWT,
    State(ctx): State<AppContext>,
    Path(dongle_id): Path<String>,
) -> impl IntoResponse {
    // Never consume on read — only DELETE /next clears the active destination.
    // Consuming on GET caused the device to self-clear its route 15 s after receiving it.
    let device_model = match authorize_device_access(&auth, &ctx.db, &dongle_id).await {
        Ok(d) => d,
        Err(err_resp) => return err_resp.into_response(),
    };
    let consume = false;

    if let Some(locations_json) = device_model.locations.as_ref() {
        let mut locations: Vec<SavedLocation> =
            serde_json::from_value(locations_json.clone()).unwrap_or_default();

        if let Some(next_location) = locations.iter_mut().find(|loc| loc.next) {
            let cloned_location = next_location.clone();

            if consume {
                next_location.next = false;
                let mut active_device_model = device_model.into_active_model();
                active_device_model.locations =
                    ActiveValue::Set(Some(serde_json::to_value(&locations).unwrap()));
                if let Err(e) = active_device_model.update(&ctx.db).await {
                    tracing::error!("Failed to update device locations. DB Error: {}", e);
                    return (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        format::json(serde_json::Value::Null),
                    )
                        .into_response();
                }
            }

            return Json(json!({
                "place_name": cloned_location.place_name,
                "place_details": cloned_location.place_details,
                "latitude": cloned_location.latitude,
                "longitude": cloned_location.longitude
            }))
            .into_response();
        }
    }

    (StatusCode::OK, Json(serde_json::Value::Null)).into_response()
}

#[derive(Serialize, Deserialize, Debug, Clone)]
struct SavedLocation {
    next: bool,
    id: uuid::Uuid,
    dongle_id: String,
    place_name: String,
    place_details: String,
    latitude: f64,
    longitude: f64,
    save_type: String, // Could be an enum, but using String for simplicity
    label: Option<String>,
    modified: String,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
struct PutSavedLocation {
    place_name: String,
    place_details: String,
    latitude: f64,
    longitude: f64,
    save_type: String, // Could be an enum, but using String for simplicity
    label: Option<String>,
}

async fn put_locations(
    auth: MyJWT,
    State(ctx): State<AppContext>,
    Path(dongle_id): Path<String>,
    Json(destination): Json<PutSavedLocation>,
) -> Result<Response, crate::loco_rs::Error> {
    let device_model = match authorize_device_access(&auth, &ctx.db, &dongle_id).await {
        Ok(d) => d,
        Err(err_resp) => return Ok(err_resp.into_response()),
    };
    let mut active_device = device_model.into_active_model();

    // Deserialize the current locations
    let mut locations: Vec<SavedLocation> =
        if let Some(locations_json) = active_device.locations.as_ref() {
            serde_json::from_value(locations_json.clone()).unwrap_or_default()
        } else {
            Vec::new()
        };

    // Check if the label exists and update, otherwise add the new location
    let mut location_found = false;
    for loc in locations.iter_mut() {
        if loc.label == destination.label {
            // Update existing location
            loc.place_name = destination.place_name.clone();
            loc.place_details = destination.place_details.clone();
            loc.latitude = destination.latitude;
            loc.longitude = destination.longitude;
            loc.save_type = destination.save_type.clone();
            loc.modified = chrono::Utc::now().timestamp_millis().to_string();
            location_found = true;
            break;
        }
    }

    if !location_found {
        let new_location = SavedLocation {
            id: uuid::Uuid::new_v4(),
            dongle_id: dongle_id.clone(),
            place_name: destination.place_name.clone(),
            place_details: destination.place_details.clone(),
            latitude: destination.latitude,
            longitude: destination.longitude,
            save_type: destination.save_type.clone(),
            label: if destination.label.is_none() {
                Some(destination.place_name.clone())
            } else {
                destination.label.clone()
            },
            modified: chrono::Utc::now().timestamp_millis().to_string(),
            next: false,
        };
        locations.push(new_location);
    }

    // Serialize the updated locations back to JSON
    active_device.locations = ActiveValue::Set(Some(serde_json::to_value(locations)?));

    // Update the device model in the database
    match active_device.update(&ctx.db).await {
        Ok(_) => Ok((StatusCode::OK, Json(json!({ "success": true }))).into_response()), // Respond with success
        Err(e) => {
            tracing::error!("Failed to update device locations. DB Error {}", e);
            Ok((
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": "Failed to update location" })),
            )
                .into_response())
        }
    }
}

async fn get_locations(
    auth: MyJWT,
    State(ctx): State<AppContext>,
    Path(dongle_id): Path<String>,
) -> Result<Response> {
    let device_model = match authorize_device_access(&auth, &ctx.db, &dongle_id).await {
        Ok(d) => d,
        Err(err_resp) => return Ok(err_resp.into_response()),
    };
    let locations: Value = device_model.locations.unwrap_or_default();
    Ok((StatusCode::OK, Json(locations)).into_response())
}

#[derive(Serialize)]
struct RTCIceServer {
    urls: String,
    username: String,
    credential: String,
}

fn generate_turn_credentials(secret_key: &str) -> (String, String) {
    // Get the current UNIX timestamp (valid for 1 hour)
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        + 3600;

    let username = timestamp.to_string();

    // Generate HMAC-SHA256 hash as the password
    let mut mac = HmacSha256::new_from_slice(secret_key.as_bytes()).expect("HMAC accepts any key");
    mac.update(username.as_bytes());
    let credential = base64::Engine::encode(
        &base64::engine::general_purpose::STANDARD,
        mac.finalize().into_bytes(),
    );

    (username, credential)
}

async fn get_ice_servers(_auth: MyJWT) -> Result<Json<Vec<RTCIceServer>>, StatusCode> {
    let stun_url =
        env_nonempty("STUN_URL").unwrap_or_else(|| "stun:stun.l.google.com:19302".to_string());
    let mut ice_servers = vec![RTCIceServer {
        urls: stun_url,
        username: String::new(),
        credential: String::new(),
    }];

    if let (Some(turn_urls), Some(turn_secret)) =
        (env_nonempty("TURN_URL"), env_nonempty("TURN_SECRET"))
    {
        let (username, credential) = generate_turn_credentials(&turn_secret);
        for url in turn_urls
            .split(',')
            .map(str::trim)
            .filter(|u| !u.is_empty())
        {
            ice_servers.push(RTCIceServer {
                urls: url.to_string(),
                username: username.clone(),
                credential: credential.clone(),
            });
        }
    }

    Ok(Json(ice_servers))
}

#[derive(Serialize, Deserialize, Debug)]
struct DeleteLocation {
    id: String,
}

async fn delete_location(
    auth: MyJWT,
    State(ctx): State<AppContext>,
    Path(dongle_id): Path<String>,
    Json(payload): Json<DeleteLocation>,
) -> Result<Response, crate::loco_rs::Error> {
    let device_model = match authorize_device_access(&auth, &ctx.db, &dongle_id).await {
        Ok(d) => d,
        Err(err_resp) => return Ok(err_resp.into_response()),
    };
    let mut active_device = device_model.into_active_model();

    // Deserialize the current locations
    let mut locations: Vec<SavedLocation> =
        if let Some(locations_json) = active_device.locations.as_ref() {
            serde_json::from_value(locations_json.clone()).unwrap_or_default()
        } else {
            Vec::new()
        };

    // Find and remove the location with the matching id
    let original_len: usize = locations.len();
    locations.retain(|loc: &SavedLocation| loc.id.to_string() != payload.id);

    if locations.len() == original_len {
        // If no location was removed, respond with an error
        return Ok((
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "Location not found" })),
        )
            .into_response());
    }

    // Serialize the updated locations back to JSON
    active_device.locations = ActiveValue::Set(Some(serde_json::to_value(locations)?));

    // Update the device model in the database
    match active_device.update(&ctx.db).await {
        Ok(_) => Ok((StatusCode::OK, Json(json!({ "success": true }))).into_response()),
        Err(e) => {
            tracing::error!(
                "Failed to update device locations after deletion. DB Error {}",
                e
            );
            Ok((
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": "Failed to delete location" })),
            )
                .into_response())
        }
    }
}

async fn clear_nav_destination(
    auth: MyJWT,
    State(ctx): State<AppContext>,
    Path(dongle_id): Path<String>,
) -> Result<Response, crate::loco_rs::Error> {
    use crate::controllers::ws::JsonRpcRequest;

    let device_model = match authorize_device_access(&auth, &ctx.db, &dongle_id).await {
        Ok(d) => d,
        Err(err_resp) => return Ok(err_resp.into_response()),
    };
    let mut active_device = device_model.into_active_model();

    let mut locations: Vec<SavedLocation> =
        if let Some(locations_json) = active_device.locations.as_ref() {
            serde_json::from_value(locations_json.clone()).unwrap_or_default()
        } else {
            Vec::new()
        };

    let deleted = locations
        .iter()
        .find(|loc| loc.next)
        .map(|loc| Destination {
            latitude: loc.latitude,
            longitude: loc.longitude,
            place_details: loc.place_details.clone(),
            place_name: loc.place_name.clone(),
        })
        .unwrap_or_default();
    for loc in locations.iter_mut() {
        loc.next = false;
    }
    active_device.locations = ActiveValue::Set(Some(serde_json::to_value(locations)?));

    let clear_msg = JsonRpcRequest {
        method: "setNavDestination".to_string(),
        params: Some(
            serde_json::json!({ "latitude": 0, "longitude": 0, "place_name": null, "place_details": null }),
        ),
        ..Default::default()
    };
    DMQM::insert_msg(&ctx.db, &dongle_id, clear_msg).await?;

    match active_device.update(&ctx.db).await {
        Ok(_) => Ok((
            StatusCode::OK,
            Json(json!({ "success": true, "deleted": deleted })),
        )
            .into_response()),
        Err(e) => {
            tracing::error!("Failed to clear nav destination: {}", e);
            Ok((
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": "Failed to clear" })),
            )
                .into_response())
        }
    }
}

/// POST /v1/navigation/:dongle_id/favorite
/// Queues an Athena call to write the address into the device's MapboxFavorites param.
/// Uses POST so the browser never issues a PUT/DELETE preflight.
#[derive(Serialize, Deserialize)]
struct SetFavoriteRequest {
    address: String,
    save_type: String, // "home" | "work" | "favorite"
    label: Option<String>,
}

async fn set_nav_favorite(
    auth: MyJWT,
    State(ctx): State<AppContext>,
    Path(dongle_id): Path<String>,
    Json(body): Json<SetFavoriteRequest>,
) -> Result<Response, crate::loco_rs::Error> {
    use crate::controllers::ws::JsonRpcRequest;

    if let Err(err_resp) = authorize_device_access(&auth, &ctx.db, &dongle_id).await {
        return Ok(err_resp.into_response());
    }

    let msg = JsonRpcRequest {
        method: "setNavFavorite".to_string(),
        params: Some(serde_json::json!({
            "address":   body.address,
            "save_type": body.save_type,
            "label":     body.label,
        })),
        ..Default::default()
    };
    DMQM::insert_msg(&ctx.db, &dongle_id, msg).await?;

    Ok((StatusCode::OK, Json(json!({ "success": true }))).into_response())
}

pub fn routes() -> Routes {
    Routes::new()
        .prefix("v1")
        //.add("/echo", post(echo))
        .add("/me", get(get_me))
        .add("/me/devices", get(get_my_devices))
        .add("/me/jwt", get(get_me_jwt))
        .add("/route/{fullname}", get(route_info))
        .add("/route/{fullname}", patch(patch_route))
        .add("/route/{fullname}/files", get(get_route_files))
        .add("/route/{fullname}/qcamera.m3u8", get(get_qcam_stream))
        .add(
            "/route/{fullname}/share_signature",
            get(get_share_signature),
        )
        .add("/{dongleId}/upload_urls/", post(upload_urls_handler))
        .add(".4/{dongleId}/upload_url/", get(get_upload_url))
        .add("/devices/{dongle_id}/routes_segments", get(route_segment))
        .add("/devices/{dongle_id}/routes", get(route_segment))
        .add(
            "/devices/{dongle_id}/routes/preserved",
            get(preserved_routes),
        )
        .add("/devices/{dongle_id}/unpair", post(unpair))
        .add("/devices/{dongle_id}/location", get(device_location))
        .add("/devices/{dongle_id}/firehose", post(set_firehose))
        .add(".1/devices/{dongle_id}/stats", get(device_stats))
        .add("/devices/{dongle_id}/users", get(device_users))
        .add("/devices/{dongle_id}/add_user", post(add_user))
        .add("/devices/{dongle_id}/del_user", post(del_user))
        .add(
            "/devices/{dongle_id}",
            get(device_info).patch(update_device_alias),
        )
        .add(".1/devices/{dongle_id}", get(device_info))
        .add(
            "/navigation/{dongle_id}/set_destination",
            post(set_destination),
        )
        .add(
            "/navigation/{dongle_id}/locations",
            get(get_locations)
                .put(put_locations)
                .delete(delete_location),
        )
        .add(
            "/navigation/{dongle_id}/next",
            get(get_next_destination).delete(clear_nav_destination),
        )
        .add("/navigation/{dongle_id}/favorite", post(set_nav_favorite))
        .add("/iceservers", get(get_ice_servers))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transform_route_string_handles_drive_crash_boot_and_unknown_formats() {
        assert_eq!(
            transform_route_string("2024-03-02--19-02-46--0--rlog.bz2"),
            "2024-03-02--19-02-46/0/rlog.bz2"
        );
        assert_eq!(
            transform_route_string("0000008c--8a84371aea--12/qcamera.ts"),
            "0000008c--8a84371aea/12/qcamera.ts"
        );
        assert_eq!(
            transform_route_string("crash/0000008c--8a84371aea_deadbeef_crash.log"),
            "crash/0000008c--8a84371aea/deadbeef/crash.log"
        );
        assert_eq!(
            transform_route_string("boot/2024-03-02--19-02-46.bz2"),
            "boot/2024-03-02--19-02-46.bz2"
        );
        assert_eq!(transform_route_string("unrecognized/path"), "Invalid");
    }

    #[tokio::test]
    async fn sort_keys_to_response_buckets_media_and_log_urls() {
        let keys = vec![
            "https://api/fcamera.hevc".into(),
            "https://api/dcamera.hevc".into(),
            "https://api/qcamera.ts".into(),
            "https://api/ecameras.hevc".into(),
            "https://api/qlog.zst".into(),
            "https://api/rlog.bz2".into(),
            "https://api/ignored.txt".into(),
        ];
        let res = sort_keys_to_response(keys).await;
        assert_eq!(res.cameras, vec!["https://api/fcamera.hevc"]);
        assert_eq!(res.dcameras, vec!["https://api/dcamera.hevc"]);
        assert_eq!(res.qcameras, vec!["https://api/qcamera.ts"]);
        assert_eq!(res.ecameras, vec!["https://api/ecameras.hevc"]);
        assert_eq!(res.qlogs, vec!["https://api/qlog.zst"]);
        assert_eq!(res.logs, vec!["https://api/rlog.bz2"]);
    }

    #[test]
    fn expiry_validation_clamps_and_defaults() {
        let mut q = UploadUrlQuery {
            path: "p".into(),
            expiry_days: None,
        };
        q.validate_expiry();
        assert_eq!(q.expiry_days, Some(1));

        q.expiry_days = Some(7);
        q.validate_expiry();
        assert_eq!(q.expiry_days, Some(7));

        q.expiry_days = Some(0);
        q.validate_expiry();
        assert_eq!(q.expiry_days, Some(30));

        q.expiry_days = Some(99);
        q.validate_expiry();
        assert_eq!(q.expiry_days, Some(30));
    }

    #[test]
    fn generate_turn_credentials_produces_future_timestamp_and_base64_hmac() {
        let (username, credential) = generate_turn_credentials("turn-secret");
        let ts: u64 = username.parse().expect("username should be unix timestamp");
        assert!(ts > 1_700_000_000);
        assert!(!credential.is_empty());
    }
}
