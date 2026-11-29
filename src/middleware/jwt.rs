//! # JSON Web Token (JWT) and Password Hashing
//!
//! This module provides functionality for working with JSON Web Tokens (JWTs)
//! and password hashing.

use jsonwebtoken::{
    decode, encode, errors::Result as JWTResult, get_current_timestamp, Algorithm, DecodingKey,
    EncodingKey, Header, TokenData, Validation,
};
use serde::{Deserialize, Serialize};

/// Represents the default JWT algorithm used by the [`JWT`] struct.
const JWT_ALGORITHM: Algorithm = Algorithm::HS512;

/// Represents the claims associated with a user JWT.
#[derive(Debug, Serialize, Deserialize)]
pub struct UserClaims {
    pub identity: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    nbf: usize,
    iat: usize,
    exp: usize,
}

/// Represents the JWT configuration and operations.
///
/// # Example
/// ```rust
/// use connect::middleware::jwt;
///
/// jwt::JWT::new("PqRwLF2rhHe8J22oBeHy");
/// ```
pub struct JWT {
    secret: String,
    algorithm: Algorithm,
}

impl JWT {
    /// Creates a new [`JWT`] instance with the specified secret key.
    #[must_use]
    pub fn new(secret: &str) -> Self {
        Self {
            secret: secret.to_string(),
            algorithm: JWT_ALGORITHM,
        }
    }

    /// Override the default  JWT algorithm to be used.
    #[must_use]
    pub fn algorithm(mut self, algorithm: Algorithm) -> Self {
        self.algorithm = algorithm;
        self
    }

    /// Generates a new JWT with specified claims and an expiration time.
    ///
    /// # Errors
    ///
    /// returns [`JWTResult`] error when could not generate JWT token. can be an
    /// invalid secret.
    ///
    /// # Example
    /// ```rust
    /// use connect::middleware::jwt::JWT;
    ///
    /// let _ = JWT::new("PqRwLF2rhHe8J22oBeHy").generate_token(&604800, "PID".to_string());
    /// ```
    pub fn generate_token(&self, expiration: &u64, identity: String) -> JWTResult<String> {
        self.generate_token_with_scope(expiration, identity, None)
    }

    /// Generates a new JWT restricted to a specific scope (e.g. `media:<dongle_id>`).
    ///
    /// # Errors
    ///
    /// Returns [`JWTResult`] error if encoding fails or the secret is invalid.
    pub fn generate_scoped_token(
        &self,
        expiration: &u64,
        identity: String,
        scope: String,
    ) -> JWTResult<String> {
        self.generate_token_with_scope(expiration, identity, Some(scope))
    }

    fn generate_token_with_scope(
        &self,
        expiration: &u64,
        identity: String,
        scope: Option<String>,
    ) -> JWTResult<String> {
        #[allow(clippy::cast_possible_truncation)]
        let exp = (get_current_timestamp() + expiration) as usize;
        let nbf = get_current_timestamp() as usize;
        let iat = nbf;
        let claims = UserClaims {
            identity,
            scope,
            exp,
            nbf,
            iat,
        };

        let token = encode(
            &Header::new(self.algorithm),
            &claims,
            &EncodingKey::from_base64_secret(&self.secret)?,
        )?;

        Ok(token)
    }

    /// Validates the authenticity and expiration of a given JWT.
    /// If Token is valid, decode the Token Claims.
    ///
    /// # Errors
    ///
    /// returns [`JWTResult`] error when could not convert the given token to
    /// [`UserClaims`], if the `secret` is invalid or token is expired.
    ///
    /// # Example
    /// ```rust
    /// use connect::middleware::jwt;
    /// jwt::JWT::new("PqRwLF2rhHe8J22oBeHy").validate("JWT-TOKEN");
    /// ```
    pub fn validate(&self, token: &str) -> JWTResult<TokenData<UserClaims>> {
        decode::<UserClaims>(
            token,
            &DecodingKey::from_base64_secret(&self.secret)?,
            &Validation::new(self.algorithm),
        )
    }

    pub fn validate_pem(&self, token: &str, pem: &[u8]) -> JWTResult<TokenData<UserClaims>> {
        // Select decoding key based on configured algorithm (RSA vs EC)
        let key = match self.algorithm {
            Algorithm::ES256 | Algorithm::ES384 => DecodingKey::from_ec_pem(pem)?,
            _ => DecodingKey::from_rsa_pem(pem)?,
        };

        decode::<UserClaims>(token, &key, &Validation::new(self.algorithm))
    }

    pub fn parse_unverified(&self, token: &str) -> JWTResult<TokenData<UserClaims>> {
        jsonwebtoken::dangerous::insecure_decode::<UserClaims>(token)
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    #[rstest]
    #[case(60)]
    #[case(3600)]
    #[tokio::test]
    async fn can_generate_token(#[case] expiration: u64) {
        let jwt = JWT::new("PqRwLF2rhHe8J22oBeHy");
        let token = jwt.generate_token(&expiration, "pid".to_string()).unwrap();

        let token_data = jwt
            .validate(&token)
            .expect("generated token should validate");
        assert_eq!(token_data.claims.identity, "pid");
        assert_eq!(
            token_data.claims.exp - token_data.claims.iat,
            expiration as usize
        );
    }
}
