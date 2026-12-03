use std::fmt;

use serde::{Deserialize, Serialize};

/// Expose a credential only at the upstream or private storage boundary.
#[derive(Clone, Deserialize, Serialize)]
#[serde(transparent)]
pub struct Secret(String);

impl Secret {
    pub fn new(value: String) -> Option<Self> {
        (!value.is_empty()).then_some(Self(value))
    }

    pub fn expose(&self) -> &str {
        &self.0
    }

    pub fn is_header_token(&self) -> bool {
        (1..=4096).contains(&self.0.len()) && self.0.bytes().all(|byte| byte.is_ascii_graphic())
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("[redacted]")
    }
}

impl fmt::Display for Secret {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self, formatter)
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Session {
    pub token: Secret,
    pub user: Option<User>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct User {
    pub id: Option<u64>,
    pub credential_id: Option<u64>,
}

impl Session {
    pub fn from_login_body(body: &str) -> Result<Self, SessionError> {
        #[derive(Deserialize)]
        struct LoginResponse {
            user_auth_token: Secret,
            user: Option<serde_json::Value>,
        }

        let response: LoginResponse =
            serde_json::from_str(body).map_err(|_| SessionError::Upstream)?;
        let token = response.user_auth_token;
        if !token.is_header_token() {
            return Err(SessionError::Upstream);
        }
        let user = response
            .user
            .filter(|user| user.is_object())
            .map(|user| User {
                id: user["id"].as_u64(),
                credential_id: user["credential"]["id"].as_u64(),
            });
        Ok(Self { token, user })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionError {
    Expired,
    Unconfigured,
    Unavailable,
    Upstream,
    RateLimited,
}

impl SessionError {
    pub const fn code(self) -> &'static str {
        match self {
            Self::Expired => "session_expired",
            Self::Unconfigured => "session_unconfigured",
            Self::Unavailable => "session_unavailable",
            Self::Upstream => "session_upstream_error",
            Self::RateLimited => "session_upstream_rate_limited",
        }
    }

    pub const fn http_status(self) -> u16 {
        match self {
            Self::Expired | Self::Unconfigured | Self::Unavailable | Self::RateLimited => 503,
            Self::Upstream => 502,
        }
    }

    pub const fn from_upstream_status(status: u16) -> Self {
        match status {
            401 => Self::Expired,
            429 => Self::RateLimited,
            _ => Self::Upstream,
        }
    }
}

#[derive(Debug)]
pub enum Login<'a> {
    Token(&'a Secret),
    Password {
        email: &'a Secret,
        password: &'a Secret,
    },
}

impl Login<'_> {
    pub fn form(&self) -> Secret {
        let mut form = url::form_urlencoded::Serializer::new(String::new());
        form.append_pair("extra", "partner");
        if let Self::Password { email, password } = self {
            form.append_pair("username", email.expose());
            form.append_pair("password", password.expose());
        }
        Secret(form.finish())
    }
}

pub async fn login(
    token: Option<&Secret>,
    fallback: Option<(&Secret, &Secret)>,
    attempt: impl AsyncFn(Login<'_>) -> Result<Session, SessionError>,
) -> Result<Session, SessionError> {
    if let Some(token) = token {
        match attempt(Login::Token(token)).await {
            Err(SessionError::Expired) if fallback.is_some() => {}
            result => return result,
        }
    }
    let (email, password) = fallback.ok_or(SessionError::Unconfigured)?;
    let result = attempt(Login::Password { email, password }).await;
    if token.is_some() {
        // A failed password fallback leaves the saved token rejected.
        return result.map_err(|_| SessionError::Expired);
    }
    result
}

/// An owner call may distinguish a rejected user token from other upstream errors.
/// The callback receives the session rejected by the upstream, so another request's
/// successful refresh can be reused.
pub async fn retry_unauthorized<T, S>(
    session: S,
    attempt: impl AsyncFn(&S) -> Result<T, SessionError>,
    refresh: impl AsyncFnOnce(S) -> Result<S, SessionError>,
) -> Result<T, SessionError> {
    match attempt(&session).await {
        Err(SessionError::Expired) => {
            let session = refresh(session).await?;
            attempt(&session).await
        }
        result => result,
    }
}
