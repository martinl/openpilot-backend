#![allow(clippy::unused_async)]
use crate::loco_rs::prelude::*;
use axum::{
    body::Body,
    extract::{Form, Query, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::IntoResponse,
};
use hex;
use jsonwebtoken::{decode, decode_header, Algorithm, DecodingKey, TokenData, Validation};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::env;

use crate::models::users::OAuthUserParams;
use crate::models::{devices::DM, users::UM};

#[derive(Debug, Deserialize, Serialize)]
pub struct DeviceClaims {
    pub register: bool,
    pub exp: i64,
}

///Query parameters
//
/// imei: Device IMEI
///
/// imei2: Device IMEI, second slot
///
/// serial: Device Serial
///
/// public_key: 2048-bit RSA Public Key
///
/// register_token: JWT token signed by your private key containing payload: {"register": True}
#[derive(Debug, Deserialize, Serialize)]
pub struct DeviceRegistrationParams {
    pub imei: String,
    pub imei2: String,
    pub serial: String,
    pub public_key: String,
    pub register_token: String,
}
impl DeviceRegistrationParams {
    pub fn generate_dongle_id(&self) -> String {
        let mut hasher = Sha256::new();

        // Concatenate the device info
        hasher.update(&self.imei);
        hasher.update(&self.imei2);
        hasher.update(&self.serial);
        hasher.update(&self.public_key);

        // Compute the hash
        let result = hasher.finalize();

        // Encode the hash in hexadecimal and trim to 16 characters
        let hex_encoded = hex::encode(result);
        hex_encoded[0..16].to_string() // Take only the first 16 characters
    }
}

/// Key     Type    Description
///
///"dongle_id"     (string)    Dongle ID
///
///"access_token"  (string)    JWT token (see Authentication)
#[derive(Debug, Deserialize, Serialize)]
struct PilotAuthResponse {
    dongle_id: String,
    access_token: String,
}

async fn decode_register_token(
    params: &DeviceRegistrationParams,
) -> Option<TokenData<DeviceClaims>> {
    let alg = decode_header(&params.register_token).ok()?.alg;

    let (validation, key) = match alg {
        Algorithm::RS256 | Algorithm::RS384 | Algorithm::RS512 => {
            let key = DecodingKey::from_rsa_pem(params.public_key.as_bytes()).ok()?;
            (Validation::new(alg), key)
        }
        Algorithm::ES256 | Algorithm::ES384 => {
            let key = DecodingKey::from_ec_pem(params.public_key.as_bytes()).ok()?;
            (Validation::new(alg), key)
        }
        _ => return None,
    };

    decode::<DeviceClaims>(&params.register_token, &key, &validation).ok()
}

fn registration_enabled() -> bool {
    env::var("REGISTRATION_ENABLED")
        .map(|v| !matches!(v.trim().to_ascii_lowercase().as_str(), "false" | "0" | "no"))
        .unwrap_or(true)
}

pub async fn pilotauth(
    State(ctx): State<AppContext>,
    Query(params): Query<DeviceRegistrationParams>,
) -> axum::response::Response {
    if !registration_enabled() {
        return (StatusCode::FORBIDDEN, "Device registration is disabled").into_response();
    }
    let Some(token_data) = decode_register_token(&params).await else {
        return (StatusCode::UNAUTHORIZED, "Invalid register_token").into_response();
    };
    if !token_data.claims.register {
        return (StatusCode::UNAUTHORIZED, "Invalid register_token").into_response();
    }

    let dongle_id = params.generate_dongle_id();
    let result = DM::register_device(&ctx.db, params, &dongle_id).await;
    match result {
        Ok(_) => {
            tracing::info!("Device registered: {}", &dongle_id);
            (
                StatusCode::OK,
                format::json(PilotAuthResponse {
                    dongle_id,
                    access_token: "".into(),
                }),
            )
                .into_response()
        }
        Err(result) => {
            tracing::error!("Failed to register device: {} {}", dongle_id, result);
            (
                StatusCode::FORBIDDEN,
                Err::<axum::response::Response, _>(crate::loco_rs::Error::Model(result)),
            )
                .into_response()
        }
    }
}

/// pair_token  JWT Token signed by your EON private key containing payload {"identity": <dongle-id>, "pair": true}
#[derive(Debug, Deserialize, Serialize)]
struct DevicePairParams {
    pair_token: String,
}

#[derive(Debug, Deserialize, Serialize)]
struct DevicePairResponse {
    first_pair: bool,
    dongle_id: String,
}

#[derive(Debug, Deserialize, Serialize)]
struct DevicePairClaims {
    identity: String,
    pair: bool,
}

async fn decode_pair_token(
    ctx: &AppContext,
    jwt: &str,
) -> Result<DevicePairClaims, jsonwebtoken::errors::Error> {
    let token_data = jsonwebtoken::dangerous::insecure_decode::<DevicePairClaims>(jwt)?;

    let device = DM::find_device(&ctx.db, &token_data.claims.identity)
        .await
        .map_err(|_| {
            jsonwebtoken::errors::Error::from(jsonwebtoken::errors::ErrorKind::InvalidSubject)
        })?;

    let alg = token_data.header.alg;
    let key = match alg {
        Algorithm::RS256 => DecodingKey::from_rsa_pem(device.public_key.as_bytes()),
        Algorithm::ES256 => DecodingKey::from_ec_pem(device.public_key.as_bytes()),
        _ => return Err(jsonwebtoken::errors::ErrorKind::InvalidAlgorithm.into()),
    }?;

    let claims = decode::<DevicePairClaims>(jwt, &key, &Validation::new(alg));
    match claims {
        Ok(token_data) => Ok(token_data.claims),
        Err(e) => Err(e),
    }
}

async fn pilotpair(
    auth: crate::middleware::auth::MyJWT,
    State(ctx): State<AppContext>,
    Form(params): Form<DevicePairParams>,
) -> impl IntoResponse {
    let claims = match decode_pair_token(&ctx, &params.pair_token).await {
        Ok(claims) => claims,
        Err(e) => {
            tracing::error!("Got and invalid pair token: {}", e);
            return Ok((StatusCode::BAD_REQUEST, "Got an invalid pair token").into_response());
        }
    };

    if claims.pair {
        let user_model = UM::find_by_identity(&ctx.db, &auth.claims.identity).await?;
        let device_model = DM::find_device(&ctx.db, &claims.identity).await?;
        let first_pair = device_model.owner_id.is_none();
        let dongle_id = device_model.dongle_id.clone();

        if first_pair {
            // only pair if it wasn't already
            let mut active_device_model = device_model.into_active_model();
            active_device_model.owner_id = ActiveValue::Set(Some(user_model.id));
            active_device_model.update(&ctx.db).await?;
            return format::json(DevicePairResponse {
                first_pair,
                dongle_id,
            });
        }
        Ok((StatusCode::FORBIDDEN, "This device is already paired").into_response())
    } else {
        Ok((
            StatusCode::BAD_REQUEST,
            "If you want to pair, 'pair' should be true!",
        )
            .into_response())
    }
}

#[derive(Debug, Deserialize, Serialize)]
pub struct GithubAuthParams {
    code: String,
    state: Option<String>,
    provider: Option<String>,
}

fn extract_authority(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return None;
    }
    let candidate = if trimmed.contains("://") {
        trimmed.to_string()
    } else {
        if trimmed.contains(['/', '\\', '@', '?', '#']) || trimmed.chars().any(char::is_whitespace)
        {
            return None;
        }
        format!("https://{trimmed}")
    };
    let parsed = url::Url::parse(&candidate).ok()?;
    if !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.path() != "/"
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return None;
    }
    let host = parsed.host_str()?;
    match parsed.port() {
        Some(port) => Some(format!("{host}:{port}")),
        None => Some(host.to_string()),
    }
}

fn is_allowed_oauth_redirect_authority(authority: &str) -> bool {
    let allow_localhost = env::var("OAUTH_ALLOW_LOCALHOST")
        .map(|v| !matches!(v.trim().to_ascii_lowercase().as_str(), "false" | "0" | "no"))
        .unwrap_or(true);

    let host_only = authority.split(':').next().unwrap_or_default();
    if allow_localhost && (host_only == "localhost" || host_only == "127.0.0.1") {
        return true;
    }

    for var in [
        "FRONTEND_URL",
        "FRONTEND_ENDPOINT",
        "USERADMIN_URL",
        "USERADMIN_HOST",
    ] {
        if let Ok(val) = env::var(var) {
            if let Some(allowed) = extract_authority(&val) {
                if allowed.eq_ignore_ascii_case(authority) {
                    return true;
                }
            }
        }
    }
    false
}

fn build_oauth_redirect_url(state: &str, code: &str) -> Option<String> {
    let parts: Vec<&str> = state.split(',').collect();
    if parts.len() != 2 {
        return None;
    }
    let authority = extract_authority(parts[1])?;
    if !is_allowed_oauth_redirect_authority(&authority) {
        return None;
    }
    let host_only = authority.split(':').next().unwrap_or_default();
    let scheme = if host_only == "localhost" || host_only == "127.0.0.1" {
        "http"
    } else {
        "https"
    };
    let url = url::Url::parse_with_params(
        &format!("{scheme}://{authority}/auth/"),
        &[("provider", "h"), ("code", code)],
    )
    .ok()?;
    Some(url.to_string())
}

async fn github_redirect_handler(
    State(_ctx): State<AppContext>,
    Query(params): Query<GithubAuthParams>,
) -> Result<impl IntoResponse, StatusCode> {
    let state = params.state.as_deref().ok_or(StatusCode::BAD_REQUEST)?;
    let redirect_url =
        build_oauth_redirect_url(state, &params.code).ok_or(StatusCode::BAD_REQUEST)?;

    let mut headers = HeaderMap::new();
    headers.insert(
        header::LOCATION,
        HeaderValue::from_str(&redirect_url).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?,
    );

    Ok((StatusCode::FOUND, headers))
}

#[derive(Deserialize, Serialize)]
pub struct GithubUser {
    pub id: u64,
    pub email: Option<String>,
}

#[derive(Deserialize, Serialize)]
struct GithubEmail {
    email: String,
    primary: bool,
    verified: bool,
}

async fn fetch_github_primary_email(
    client: &reqwest::Client,
    access_token: &str,
) -> Option<String> {
    let response = client
        .get("https://api.github.com/user/emails")
        .header("Authorization", format!("Bearer {}", access_token))
        .header("User-Agent", "Connect")
        .send()
        .await
        .ok()?;
    let emails: Vec<GithubEmail> = response.json().await.ok()?;
    emails
        .iter()
        .find(|e| e.primary && e.verified)
        .or_else(|| emails.iter().find(|e| e.verified))
        .map(|e| e.email.clone())
}

#[derive(Deserialize, Serialize)]
struct GithubTokenResponse {
    access_token: String,
}

pub async fn get_auth(
    // use for useradmin
    State(ctx): State<AppContext>,
    Query(params): Query<GithubAuthParams>,
) -> Result<Response> {
    let token_url = "https://github.com/login/oauth/access_token";
    let client = reqwest::Client::new();
    let response = client
        .post(token_url)
        .header("Accept", "application/json")
        .form(&[
            (
                "client_id",
                env::var("GITHUB_CLIENT").expect("GITHUB_CLIENT must be set"),
            ),
            (
                "client_secret",
                env::var("GITHUB_SECRET").expect("GITHUB_SECRET must be set"),
            ),
            ("code", params.code),
        ])
        .send()
        .await;

    let response = match response {
        Ok(response) => response,
        Err(e) => {
            tracing::error!("Github token error: {} ", e);
            return format::json("Failed");
        }
    };

    let Ok(token_response) = response.json::<GithubTokenResponse>().await else {
        tracing::warn!("GitHub OAuth token exchange did not return an access_token");
        return unauthorized("Invalid or expired GitHub OAuth code");
    };

    let user_response = client
        .get("https://api.github.com/user")
        .header(
            "Authorization",
            format!("Bearer {}", token_response.access_token),
        )
        .header("User-Agent", "Connect")
        .send()
        .await;

    let user_response = match user_response {
        Ok(user_response) => user_response,
        Err(e) => {
            tracing::error!("Failed to get github user response: {} ", e);
            return unauthorized("Failed to get github user response");
        }
    };

    let github_user: GithubUser = match user_response.json().await {
        Ok(user) => user,
        Err(e) => {
            tracing::error!("Failed to parse github user response: {} ", e);
            return unauthorized("Failed to parse github user response");
        }
    };

    let email = match github_user.email {
        Some(e) => Some(e),
        None => fetch_github_primary_email(&client, &token_response.access_token).await,
    };

    let user = UM::with_oauth(
        &ctx.db,
        &OAuthUserParams {
            name: format!("github_{}", github_user.id),
            email,
        },
    )
    .await?;

    let jwt_secret = ctx.config.get_jwt_config()?;

    let token = user
        .generate_jwt(&jwt_secret.secret, &jwt_secret.expiration)
        .or_else(|_| unauthorized("Failed to generate token!"))?;

    // Set cookie and redirect
    let cookie_name = env::var("COOKIE_NAME")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| "jwt".to_string());
    let cookie_value = match env::var("COOKIE_DOMAIN")
        .ok()
        .filter(|v| !v.trim().is_empty())
    {
        Some(domain) => format!(
            "{}={}; Path=/; HttpOnly; Secure; SameSite=Lax; Domain={};",
            cookie_name, token, domain
        ),
        None => format!(
            "{}= {}; Path=/; HttpOnly; Secure; SameSite=Lax;",
            cookie_name, token
        )
        .replace("= ", "="),
    };
    let mut headers = HeaderMap::new();
    headers.insert(header::SET_COOKIE, cookie_value.parse().unwrap());

    // Construct the redirect response manually
    let response = Response::builder()
        .status(StatusCode::FOUND)
        .header(
            header::SET_COOKIE,
            headers.get(header::SET_COOKIE).unwrap().to_str().unwrap(),
        )
        .header(header::LOCATION, "/")
        .body(Body::empty())
        .unwrap();

    Ok(response)
}

async fn post_auth(
    // used for portal
    State(ctx): State<AppContext>,
    Form(params): Form<GithubAuthParams>,
) -> Result<Response> {
    let token_url = "https://github.com/login/oauth/access_token";
    let client = reqwest::Client::new();
    let response = client
        .post(token_url)
        .header("Accept", "application/json")
        .form(&[
            (
                "client_id",
                env::var("GITHUB_CLIENT").expect("GITHUB_CLIENT must be set"),
            ),
            (
                "client_secret",
                env::var("GITHUB_SECRET").expect("GITHUB_SECRET must be set"),
            ),
            ("code", params.code),
        ])
        .send()
        .await;

    let response = match response {
        Ok(response) => response,
        Err(e) => {
            tracing::error!("Github token error: {} ", e);
            return format::json("Failed");
        }
    };

    let Ok(token_response) = response.json::<GithubTokenResponse>().await else {
        tracing::warn!("GitHub OAuth token exchange did not return an access_token");
        return unauthorized("Invalid or expired GitHub OAuth code");
    };

    let user_response = client
        .get("https://api.github.com/user")
        .header(
            "Authorization",
            format!("Bearer {}", token_response.access_token),
        )
        .header("User-Agent", "Connect")
        .send()
        .await;

    let user_response = match user_response {
        Ok(user_response) => user_response,
        Err(e) => {
            tracing::error!("Failed to get github user response: {} ", e);
            return unauthorized("Failed to get github user response");
        }
    };

    let github_user: GithubUser = match user_response.json().await {
        Ok(user) => user,
        Err(e) => {
            tracing::error!("Failed to parse github user response: {} ", e);
            return unauthorized("Failed to parse github user response");
        }
    };

    let email = match github_user.email {
        Some(e) => Some(e),
        None => fetch_github_primary_email(&client, &token_response.access_token).await,
    };

    let user = UM::with_oauth(
        &ctx.db,
        &OAuthUserParams {
            name: format!("github_{}", github_user.id),
            email,
        },
    )
    .await?;

    let jwt_secret = ctx.config.get_jwt_config()?;

    let token = user
        .generate_jwt(&jwt_secret.secret, &jwt_secret.expiration)
        .or_else(|_| unauthorized("Failed to generate token!"))?;

    format::json(GithubTokenResponse {
        access_token: token,
    })
}

/// Response for user token endpoint
#[derive(Debug, Serialize, Deserialize)]
pub struct UserTokenResponse {
    pub access_token: String,
}

/// Returns the authenticated user's JWT auth token
pub async fn get_user_token(
    auth: crate::middleware::auth::MyJWT,
    State(ctx): State<AppContext>,
) -> impl IntoResponse {
    let user_model = match auth.user_model {
        Some(user) => user,
        None => return (StatusCode::UNAUTHORIZED, "Failed to generate token").into_response(),
    };
    let jwt_secret = match ctx.config.get_jwt_config() {
        Ok(secret) => secret,
        Err(_) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to generate token",
            )
                .into_response()
        }
    };
    let token = match user_model.generate_jwt(&jwt_secret.secret, &jwt_secret.expiration) {
        Ok(token) => token,
        Err(_) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to generate token",
            )
                .into_response()
        }
    };
    match format::json(UserTokenResponse {
        access_token: token,
    }) {
        Ok(resp) => resp,
        Err(_) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to serialize token",
        )
            .into_response(),
    }
}

pub fn routes() -> Routes {
    Routes::new()
        .prefix("v2")
        .add("/pilotauth", post(pilotauth))
        .add("/pilotpair", post(pilotpair))
        .add("/auth", post(post_auth).get(get_auth))
        .add("/auth/h/redirect", get(github_redirect_handler))
        .add("/user/token", get(get_user_token))
}

#[cfg(test)]
mod tests {
    use jsonwebtoken::{encode, EncodingKey, Header};
    use serial_test::serial;

    use super::*;

    const TEST_EC_PKCS8_DER: &[u8] = &[
        48, 129, 135, 2, 1, 0, 48, 19, 6, 7, 42, 134, 72, 206, 61, 2, 1, 6, 8, 42, 134, 72, 206,
        61, 3, 1, 7, 4, 109, 48, 107, 2, 1, 1, 4, 32, 0, 159, 156, 243, 42, 150, 25, 167, 109, 167,
        237, 113, 148, 235, 10, 17, 22, 45, 43, 66, 118, 86, 174, 240, 140, 6, 220, 5, 251, 237, 1,
        89, 161, 68, 3, 66, 0, 4, 238, 228, 32, 161, 174, 169, 102, 252, 7, 162, 60, 36, 11, 44,
        168, 88, 14, 34, 87, 232, 76, 122, 44, 172, 65, 42, 66, 170, 107, 175, 141, 229, 228, 143,
        185, 145, 190, 27, 75, 208, 228, 1, 230, 39, 142, 51, 96, 137, 154, 138, 193, 138, 99, 184,
        92, 53, 249, 124, 105, 103, 237, 205, 38, 140,
    ];
    const TEST_EC_PUBLIC_PEM: &str = "-----BEGIN PUBLIC KEY-----\nMFkwEwYHKoZIzj0CAQYIKoZIzj0DAQcDQgAE7uQgoa6pZvwHojwkCyyoWA4iV+hM\neiysQSpCqmuvjeXkj7mRvhtL0OQB5ieOM2CJmorBimO4XDX5fGln7c0mjA==\n-----END PUBLIC KEY-----\n";

    #[tokio::test]
    async fn decode_register_token_verifies_signature_and_rejects_forgeries() {
        let exp = jsonwebtoken::get_current_timestamp() as i64 + 3600;
        let valid_tok = encode(
            &Header::new(Algorithm::ES256),
            &DeviceClaims {
                register: true,
                exp,
            },
            &EncodingKey::from_ec_der(TEST_EC_PKCS8_DER),
        )
        .unwrap();

        let valid_params = DeviceRegistrationParams {
            imei: "111111111111111".into(),
            imei2: "222222222222222".into(),
            serial: "ser-1".into(),
            public_key: TEST_EC_PUBLIC_PEM.into(),
            register_token: valid_tok,
        };
        let parsed = decode_register_token(&valid_params).await.unwrap();
        assert!(parsed.claims.register);

        // Invalid token string must fail
        let mut bad_params = DeviceRegistrationParams {
            register_token: "not-a-jwt".into(),
            ..DeviceRegistrationParams {
                imei: valid_params.imei.clone(),
                imei2: valid_params.imei2.clone(),
                serial: valid_params.serial.clone(),
                public_key: valid_params.public_key.clone(),
                register_token: String::new(),
            }
        };
        assert!(decode_register_token(&bad_params).await.is_none());

        // Symmetric HS256 algorithm confusion attempt must fail
        let hs_tok = encode(
            &Header::new(Algorithm::HS256),
            &DeviceClaims {
                register: true,
                exp,
            },
            &EncodingKey::from_secret(TEST_EC_PUBLIC_PEM.as_bytes()).unwrap(),
        )
        .unwrap();
        bad_params.register_token = hs_tok;
        assert!(decode_register_token(&bad_params).await.is_none());
    }

    #[test]
    #[serial]
    fn oauth_redirect_allowlist_permits_configured_hosts_and_blocks_open_redirects() {
        let prev_fe = env::var("FRONTEND_URL").ok();
        let prev_ua = env::var("USERADMIN_HOST").ok();
        let prev_local = env::var("OAUTH_ALLOW_LOCALHOST").ok();

        env::set_var("FRONTEND_URL", "https://connect.example.com");
        env::set_var("USERADMIN_HOST", "useradmin.example.com");
        env::remove_var("OAUTH_ALLOW_LOCALHOST");

        assert_eq!(
            build_oauth_redirect_url("service,connect.example.com", "abc123").as_deref(),
            Some("https://connect.example.com/auth/?provider=h&code=abc123")
        );
        assert_eq!(
            build_oauth_redirect_url("service,useradmin.example.com", "abc123").as_deref(),
            Some("https://useradmin.example.com/auth/?provider=h&code=abc123")
        );
        assert_eq!(
            build_oauth_redirect_url("service,localhost:3000", "abc123").as_deref(),
            Some("http://localhost:3000/auth/?provider=h&code=abc123")
        );

        for malicious in [
            "service,evil.example.com",
            "service,connect.example.com.evil.com",
            "service,evil.com@connect.example.com",
            "service,connect.example.com/evil",
            "invalid-state-without-comma",
        ] {
            assert!(
                build_oauth_redirect_url(malicious, "abc123").is_none(),
                "expected {malicious} to be blocked"
            );
        }

        env::set_var("OAUTH_ALLOW_LOCALHOST", "false");
        assert!(build_oauth_redirect_url("service,localhost:3000", "abc123").is_none());

        match prev_fe {
            Some(v) => env::set_var("FRONTEND_URL", v),
            None => env::remove_var("FRONTEND_URL"),
        }
        match prev_ua {
            Some(v) => env::set_var("USERADMIN_HOST", v),
            None => env::remove_var("USERADMIN_HOST"),
        }
        match prev_local {
            Some(v) => env::set_var("OAUTH_ALLOW_LOCALHOST", v),
            None => env::remove_var("OAUTH_ALLOW_LOCALHOST"),
        }
    }
}
