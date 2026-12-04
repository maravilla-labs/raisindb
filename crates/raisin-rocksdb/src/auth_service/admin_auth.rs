//! Admin authentication: login, JWT token generation and validation, password change

use super::{AdminClaims, AuthService};
use chrono::{Duration, Utc};
use jsonwebtoken::{decode, encode, DecodingKey, EncodingKey, Header, Validation};
use raisin_error::Result;
use raisin_models::admin_user::{AdminInterface, DatabaseAdminUser};

impl AuthService {
    /// Authenticate a user with username and password.
    ///
    /// The bcrypt verify (~190 ms) runs on tokio's blocking pool: inline it froze every request of the server,
    /// `/health` included, for the length of each sign-in. Same checks, same errors, same order as
    /// [`Self::authenticate_blocking`], which it runs.
    pub async fn authenticate(
        &self,
        tenant_id: &str,
        username: &str,
        password: &str,
        interface: AdminInterface,
    ) -> Result<(DatabaseAdminUser, String)> {
        let this = self.clone();
        let (tenant_id, username, password) = (
            tenant_id.to_owned(),
            username.to_owned(),
            password.to_owned(),
        );
        raisin_auth::password::off_runtime(move || {
            this.authenticate_blocking(&tenant_id, &username, &password, interface)
        })
        .await
    }

    /// [`Self::authenticate`] for a caller that is already on a blocking thread (never an async handler).
    pub fn authenticate_blocking(
        &self,
        tenant_id: &str,
        username: &str,
        password: &str,
        interface: AdminInterface,
    ) -> Result<(DatabaseAdminUser, String)> {
        // Get user from store
        let mut user = self.store.get_user(tenant_id, username)?.ok_or_else(|| {
            raisin_error::Error::Unauthorized("Invalid username or password".to_string())
        })?;

        // Check if user is active
        if !user.is_active {
            return Err(raisin_error::Error::Unauthorized(
                "User account is disabled".to_string(),
            ));
        }

        // Verify password
        let password_valid = Self::verify_password(password, &user.password_hash)?;
        if !password_valid {
            return Err(raisin_error::Error::Unauthorized(
                "Invalid username or password".to_string(),
            ));
        }

        // Check if user has access to the requested interface
        if !user.can_access(interface) {
            return Err(raisin_error::Error::Forbidden(format!(
                "User does not have {:?} access",
                interface
            )));
        }

        // Record login
        user.record_login();
        self.store.update_user(&user)?;

        // Generate JWT token
        let token = self.generate_token(&user)?;

        Ok((user, token))
    }

    /// Generate a JWT token for a user
    pub fn generate_token(&self, user: &DatabaseAdminUser) -> Result<String> {
        let now = Utc::now();
        let expiry = now + Duration::hours(self.token_expiry_hours);

        let claims = AdminClaims {
            sub: user.user_id.clone(),
            username: user.username.clone(),
            tenant_id: user.tenant_id.clone(),
            access_flags: user.access_flags.clone(),
            must_change_password: user.must_change_password,
            exp: expiry.timestamp(),
            iat: now.timestamp(),
        };

        encode(
            &Header::default(),
            &claims,
            &EncodingKey::from_secret(self.jwt_secret.as_bytes()),
        )
        .map_err(|e| raisin_error::Error::Backend(format!("Failed to generate JWT token: {}", e)))
    }

    /// Validate a JWT token and extract claims
    pub fn validate_token(&self, token: &str) -> Result<AdminClaims> {
        let token_data = decode::<AdminClaims>(
            token,
            &DecodingKey::from_secret(self.jwt_secret.as_bytes()),
            &Validation::default(),
        )
        .map_err(|e| raisin_error::Error::Unauthorized(format!("Invalid token: {}", e)))?;

        Ok(token_data.claims)
    }

    /// Change a user's password. Verify and hash run on tokio's blocking pool (see [`Self::authenticate`]).
    pub async fn change_password(
        &self,
        tenant_id: &str,
        username: &str,
        old_password: &str,
        new_password: &str,
    ) -> Result<()> {
        let this = self.clone();
        let (tenant_id, username, old_password, new_password) = (
            tenant_id.to_owned(),
            username.to_owned(),
            old_password.to_owned(),
            new_password.to_owned(),
        );
        raisin_auth::password::off_runtime(move || {
            this.change_password_blocking(&tenant_id, &username, &old_password, &new_password)
        })
        .await
    }

    /// [`Self::change_password`] for a caller that is already on a blocking thread.
    pub fn change_password_blocking(
        &self,
        tenant_id: &str,
        username: &str,
        old_password: &str,
        new_password: &str,
    ) -> Result<()> {
        // Get user
        let mut user = self
            .store
            .get_user(tenant_id, username)?
            .ok_or_else(|| raisin_error::Error::NotFound("User not found".to_string()))?;

        // Verify old password
        if !Self::verify_password(old_password, &user.password_hash)? {
            return Err(raisin_error::Error::Unauthorized(
                "Invalid current password".to_string(),
            ));
        }

        // Validate new password
        Self::validate_password_strength(new_password)?;

        // Hash and update password
        let new_hash = Self::hash_password(new_password)?;
        user.update_password(new_hash);

        // Save updated user
        self.store.update_user(&user)?;

        Ok(())
    }
}
