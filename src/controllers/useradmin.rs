#![allow(clippy::unused_async)]
use crate::loco_rs::prelude::*;
use async_compression::tokio::bufread;
use axum::{
    extract::{Query, State},
    Extension,
};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio_util::io::StreamReader;
extern crate url;
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Redirect};
use std::{collections::HashMap, env, sync::LazyLock};

use crate::{
    common::{mkv_helpers, re::*},
    controllers::v2::get_auth,
    enforce_ownership_rule,
    models::{bootlogs::BM, devices::DM, routes::RM, segments::SM, users::UM},
    views,
};

#[derive(Deserialize)]
pub struct OneBox {
    onebox: Option<String>,
}

#[derive(Serialize)]
pub struct UsersTemplate {
    pub defined: bool,
    pub users: Vec<UM>,
}
#[derive(Serialize)]
pub struct RoutesTemplate {
    pub defined: bool,
    pub routes: Vec<RM>,
}
#[derive(Serialize)]
pub struct DevicesTemplate {
    pub defined: bool,
    pub devices: Vec<DM>,
}
#[derive(Serialize)]
pub struct BootlogsTemplate {
    pub defined: bool,
    pub bootlogs: Vec<BM>,
}
#[derive(Serialize)]
pub struct SegmentsTemplate {
    pub defined: bool,
    pub segments: Vec<SM>,
}

#[derive(Serialize)]
pub struct CloudlogsTemplate {
    pub defined: bool,
    // Nested summary: branch -> (map: module -> count of logs)
    pub cloudlogs: std::collections::HashMap<String, std::collections::HashMap<String, usize>>,
}

#[derive(Serialize, Default)]
pub struct MasterTemplate {
    pub api_host: String,
    pub ws_host: String,
    pub frontend_url: String,
    pub distance_unit: String,
    pub onebox: String,
    pub dongle_id: String,
    pub device_online: Option<bool>,
    pub users: Option<UsersTemplate>,
    pub segments: Option<SegmentsTemplate>,
    pub devices: Option<DevicesTemplate>,
    pub routes: Option<RoutesTemplate>,
    pub bootlogs: Option<BootlogsTemplate>,
    pub cloudlogs: Option<CloudlogsTemplate>,
}

// Function to get the event type name as a string based on the WhichReader
include!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/src/cereal/generated_event_type_names.rs"
));

pub fn get_event_name(event_type: &LogEvent::WhichReader) -> &'static str {
    generated_event_type_name(event_type)
}

static SEGMENT_FILE_REGEX: LazyLock<regex::Regex> = LazyLock::new(|| {
    let pattern = format!(r"(({DONGLE_ID})_({ROUTE_NAME})--({NUMBER})--({ALLOWED_FILENAME}$))");
    regex::Regex::new(&pattern).expect("segment file regex should compile")
});

pub async fn onebox_handler(
    auth: crate::middleware::auth::MyJWT,
    ViewEngine(v): ViewEngine<TeraView>,
    State(ctx): State<AppContext>,
    Query(params): Query<OneBox>,
    Extension(manager): Extension<std::sync::Arc<super::ws::ConnectionManager>>,
) -> Result<impl IntoResponse> {
    let user_model = match auth.user_model {
        Some(user_model) => user_model,
        None => return unauthorized("Couldn't find user"), // Error handling for when auth.user_model is None. Should never get here
    };
    let onebox = match params.onebox {
        Some(onebox) => onebox,
        None => user_model.name.clone(),
    };
    use crate::common::re::*;
    let route_match_string = format!(r"^({DONGLE_ID})([_|/|]?({ROUTE_NAME}))?");
    // Regex to match a complete canonical route name
    let re = regex::Regex::new(&route_match_string).unwrap();

    let mut canonical_route_name: Option<String> = None;
    let dongle_id: String;

    // Check for route or dongle ID
    if let Some(caps) = re.captures(&onebox) {
        dongle_id = caps[1].to_string();
        if let Some(ts) = caps.get(3) {
            canonical_route_name = Some(format!("{}|{}", dongle_id, ts.as_str()));
        }
    } else {
        dongle_id = "".to_string();
    }

    // SEC-07: non-superusers may only view data for devices they own or are authorized on.
    if !dongle_id.is_empty()
        && !user_model.superuser
        && DM::ensure_user_device(&ctx.db, user_model.id, &dongle_id)
            .await
            .is_err()
    {
        return unauthorized("Not authorized for this device");
    }

    let api_endpoint: String = env::var("API_ENDPOINT").expect("API_ENDPOINT env variable not set");
    let ws_endpoint: String = env::var("WS_ENDPOINT").expect("WS_ENDPOINT env variable not set");
    let frontend_url: String = env::var("FRONTEND_URL")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| "http://localhost:3111".to_string())
        .trim_end_matches('/')
        .to_string();

    let mut master_template = MasterTemplate {
        dongle_id: dongle_id.clone(),
        device_online: if !dongle_id.is_empty() {
            Some(manager.is_device_online(&dongle_id).await)
        } else {
            None
        },
        onebox,
        api_host: api_endpoint,
        ws_host: ws_endpoint,
        frontend_url,
        distance_unit: super::stats::configured_distance_unit().to_string(),
        ..Default::default()
    };
    if user_model.superuser {
        master_template.users = Some(UsersTemplate {
            defined: true,
            users: UM::find_all_users(&ctx.db).await,
        });
    } else {
        master_template.users = UsersTemplate {
            defined: false,
            users: vec![],
        }
        .into();
    }

    // Parse cloudlogs from the connection manager's cache and add them to the template if available.
    if !dongle_id.is_empty() {
        // Retrieve the nested logs from the cloudlog cache.
        // Here we assume the cache is stored as:
        // HashMap<String, HashMap<String, HashMap<String, Vec<Value>>>>
        // where the outer key is the device id, then branch, then module.
        let nested_logs: Option<HashMap<String, HashMap<String, Vec<Value>>>> = {
            let cloudlog_cache = manager.cloudlog_cache.read().await;
            cloudlog_cache.get(&dongle_id).cloned()
        };

        // Build a summary: for each branch and module, count the number of logs.
        let summary: HashMap<String, HashMap<String, usize>> = if let Some(nested) = nested_logs {
            let mut map = HashMap::new();
            for (branch, modules) in nested {
                let mut module_map = HashMap::new();
                for (module, logs_array) in modules {
                    module_map.insert(module, logs_array.len());
                }
                map.insert(branch, module_map);
            }
            map
        } else {
            HashMap::new()
        };

        master_template.cloudlogs = Some(CloudlogsTemplate {
            defined: !summary.is_empty(),
            cloudlogs: summary,
        });
    }

    if let Some(canonical_route) = canonical_route_name {
        let mut segment_models = Some(SM::find_segments_by_route(&ctx.db, &canonical_route).await?);
        if let Some(segment_models) = segment_models.as_mut() {
            segment_models.sort_by_key(|a| a.number);
        }

        master_template.segments = segment_models.map(|segments| SegmentsTemplate {
            defined: true,
            segments,
        });

        views::route::admin_route(v, master_template)
    } else if !dongle_id.is_empty() {
        master_template.routes = Some(RoutesTemplate {
            defined: true,
            routes: RM::find_device_routes(&ctx.db, &dongle_id).await?,
        });
        master_template.devices = Some(DevicesTemplate {
            defined: true,
            devices: DM::find_user_devices(&ctx.db, user_model.id).await,
        });
        master_template.bootlogs = Some(BootlogsTemplate {
            defined: true,
            bootlogs: BM::find_device_bootlogs(&ctx.db, &dongle_id).await?,
        });
        views::route::admin_route(v, master_template)
    } else {
        if user_model.superuser {
            master_template.devices = Some(DevicesTemplate {
                defined: true,
                devices: DM::find_all_devices(&ctx.db).await,
            });
        } else {
            master_template.devices = Some(DevicesTemplate {
                defined: true,
                devices: DM::find_user_devices(&ctx.db, user_model.id).await,
            });
        };
        // Fallback response
        views::route::admin_route(v, master_template)
    }
}

// A function that uses capnp to parse the qlog file and return the parsed data
#[derive(Deserialize)]
pub struct UlogQuery {
    pub url: String,
    pub event: Option<String>,
}

#[derive(Serialize)]
pub struct UlogText {
    pub text: String,
    pub events: Vec<String>,
    pub selected_event: Option<String>,
}

pub async fn qlog_render(
    auth: crate::middleware::auth::MyJWT,
    ViewEngine(v): ViewEngine<TeraView>,
    State(ctx): State<AppContext>,
    Extension(client): Extension<Client>,
    Query(params): Query<UlogQuery>,
) -> Result<impl IntoResponse> {
    // Validate the URL
    let response = if let Some(captures) = SEGMENT_FILE_REGEX.captures(&params.url) {
        let dongle_id = captures[2].to_string();
        if let Some(user_model) = auth.user_model {
            let device_model = DM::find_device(&ctx.db, &dongle_id).await?;
            if !user_model.superuser {
                enforce_ownership_rule!(
                    user_model.id,
                    device_model.owner_id,
                    "Can only view your own devices data!"
                );
            }
        } else {
            return Err(Error::Message("Devices can't do this".to_string()));
        }

        // Always use mkv_helpers::get_mkv_file_url with the second part (lookup key)
        let internal_file_url = mkv_helpers::get_mkv_file_url(&captures[1]);

        // Proceed with the request using the `internal_file_url`
        let request = client.get(&internal_file_url);

        // Get the data and save it as a string to pass to admin_segment_ulog
        match request.send().await {
            Ok(response) => {
                if response.status().is_success() {
                    response
                } else {
                    return Err(Error::Message(format!(
                        "Failed to get file: {}",
                        response.status()
                    )));
                }
            }
            Err(e) => {
                return Err(Error::Message(format!("Failed to get file: {}", e)));
            }
        }
    } else {
        return Err(Error::Message("Invalid file name".to_string()));
    };

    // Decompress the file
    use futures_util::TryStreamExt;
    let bytes_stream = response.bytes_stream().map_err(std::io::Error::other);

    let stream_reader = StreamReader::new(bytes_stream);

    let file_name = params.url.clone();
    let decoder: std::pin::Pin<Box<dyn tokio::io::AsyncRead + Send>> =
        if file_name.ends_with(".bz2") {
            Box::pin(bufread::BzDecoder::new(stream_reader))
        } else if file_name.ends_with(".zst") {
            Box::pin(bufread::ZstdDecoder::new(stream_reader))
        } else {
            return Err(Error::Message(
                "Invalid file type. Must end with .bz2 or .zst".to_string(),
            ));
        };

    const MAX_DECOMPRESSED_BYTES: u64 = 128 * 1024 * 1024;
    let mut capped_decoder = tokio::io::AsyncReadExt::take(decoder, MAX_DECOMPRESSED_BYTES + 1);
    let mut decompressed_data = Vec::new();
    tokio::io::AsyncReadExt::read_to_end(&mut capped_decoder, &mut decompressed_data)
        .await
        .map_err(|e| Error::Message(e.to_string()))?;
    if decompressed_data.len() as u64 > MAX_DECOMPRESSED_BYTES {
        return Err(Error::Message(
            "Decompressed log exceeds 128 MiB limit".to_string(),
        ));
    }

    let mut reader = std::io::Cursor::new(decompressed_data);
    let reader_options = capnp::message::ReaderOptions::default();

    let mut event_types: std::collections::BTreeSet<&'static str> =
        std::collections::BTreeSet::new();
    let mut unlog_data = Vec::new();
    let mut root_failures: usize = 0;

    use std::io::Write;
    while let Ok(message_reader) = capnp::serialize::read_message(&mut reader, reader_options) {
        let event = match message_reader.get_root::<LogEvent::Reader>() {
            Ok(event) => event,
            Err(_) => {
                root_failures += 1;
                continue;
            }
        };

        let Ok(event_type) = event.which() else {
            continue;
        };

        let type_name = get_event_name(&event_type);
        event_types.insert(type_name);
        if let Some(ref requested_event) = params.event {
            if type_name == requested_event.as_str() {
                writeln!(&mut unlog_data, "{:#?}", event).ok();
            }
        }
    }

    if root_failures > 0 {
        tracing::debug!("Skipped {} unreadable capnp messages", root_failures);
    }

    let event_list: Vec<String> = event_types.iter().map(|s| (*s).to_string()).collect();

    let data = if params.event.is_some() {
        String::from_utf8(unlog_data)
            .unwrap_or_else(|_| "Failed to convert log data to string".to_string())
    } else if !event_list.is_empty() {
        format!("Available event types:\n{}", event_list.join("\n"))
    } else {
        "No events found in log".to_string()
    };

    Ok(views::route::admin_segment_ulog(
        v,
        UlogText {
            text: data,
            events: event_list,
            selected_event: params.event.clone(),
        },
    ))
}

pub async fn cloudlogs_view(
    ViewEngine(v): ViewEngine<TeraView>,
    State(_ctx): State<AppContext>,
) -> Result<impl IntoResponse> {
    views::route::admin_cloudlogs(
        v,
        CloudlogsTemplate {
            defined: true,
            cloudlogs: HashMap::new(),
        },
    )
}

pub async fn login(
    ViewEngine(v): ViewEngine<TeraView>,
    State(_ctx): State<AppContext>,
) -> Result<impl IntoResponse> {
    let api_host = env::var("API_ENDPOINT").expect("API_ENDPOINT env variable not set");
    let github_client = env::var("GITHUB_CLIENT").unwrap_or_default();
    let useradmin_host = env::var("USERADMIN_HOST")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| "localhost:3112".to_string());
    let redirect_uri = format!("{}/v2/auth/h/redirect/", api_host.trim_end_matches('/'));
    let state = format!("service,{useradmin_host}");
    let github_oauth_url = url::Url::parse_with_params(
        "https://github.com/login/oauth/authorize",
        &[
            ("client_id", github_client.as_str()),
            ("redirect_uri", redirect_uri.as_str()),
            ("state", state.as_str()),
            ("scope", "read:user user:email"),
        ],
    )
    .expect("Failed to build GitHub OAuth URL")
    .to_string();

    views::auth::login(
        v,
        crate::views::auth::LoginTemplate {
            api_host,
            github_oauth_url,
        },
    )
}

pub async fn logout() -> impl IntoResponse {
    let mut headers = HeaderMap::new();
    let cookie_name = env::var("COOKIE_NAME")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| "jwt".to_string());
    let cookie_value = match env::var("COOKIE_DOMAIN").ok().filter(|v| !v.trim().is_empty()) {
        Some(domain) => format!(
            "{}=; Domain={}; Path=/; Expires=Thu, 01 Jan 1970 00:00:00 GMT; Max-Age=0; HttpOnly; Secure; SameSite=Lax",
            cookie_name, domain
        ),
        None => format!(
            "{}=; Path=/; Expires=Thu, 01 Jan 1970 00:00:00 GMT; Max-Age=0; HttpOnly; Secure; SameSite=Lax",
            cookie_name
        ),
    };

    headers.append(
        header::SET_COOKIE,
        HeaderValue::from_str(&cookie_value).expect("Invalid logout Set-Cookie header"),
    );

    (StatusCode::FOUND, headers, Redirect::to("/login"))
}

pub fn routes() -> Routes {
    Routes::new()
        .add("/", get(onebox_handler))
        .add("/login", get(login))
        .add("/auth", get(get_auth))
        .add("/cloudlogs", get(cloudlogs_view))
        .add("/qlog", get(qlog_render))
        .add("/auth/logout", get(logout))
}

#[cfg(test)]
mod tests {
    use serial_test::serial;

    use super::*;

    #[tokio::test]
    #[serial]
    async fn logout_clears_configured_cookie_and_redirects_to_login() {
        let prev_name = env::var("COOKIE_NAME").ok();
        let prev_domain = env::var("COOKIE_DOMAIN").ok();

        env::set_var("COOKIE_NAME", "jwt_test");
        env::set_var("COOKIE_DOMAIN", ".muuga.casa");
        let resp = logout().await.into_response();
        assert_eq!(resp.status(), StatusCode::FOUND);
        assert_eq!(resp.headers().get(header::LOCATION).unwrap(), "/login");
        let cookie_hdr = resp
            .headers()
            .get(header::SET_COOKIE)
            .unwrap()
            .to_str()
            .unwrap();
        assert!(cookie_hdr.starts_with("jwt_test=; Domain=.muuga.casa;"));
        assert!(cookie_hdr.contains("Max-Age=0"));
        assert!(cookie_hdr.contains("HttpOnly"));
        assert!(cookie_hdr.contains("Secure"));

        env::remove_var("COOKIE_NAME");
        env::remove_var("COOKIE_DOMAIN");
        let resp_default = logout().await.into_response();
        let cookie_default = resp_default
            .headers()
            .get(header::SET_COOKIE)
            .unwrap()
            .to_str()
            .unwrap();
        assert!(cookie_default.starts_with("jwt=; Path=/;"));
        assert!(!cookie_default.contains("Domain="));

        match prev_name {
            Some(v) => env::set_var("COOKIE_NAME", v),
            None => env::remove_var("COOKIE_NAME"),
        }
        match prev_domain {
            Some(v) => env::set_var("COOKIE_DOMAIN", v),
            None => env::remove_var("COOKIE_DOMAIN"),
        }
    }
}
