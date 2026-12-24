use std::fmt;

/// An error whose message the interface shows. Only the message crosses to the page.
#[derive(Clone, Debug, PartialEq)]
pub struct AppError {
    pub message: String,
    pub code: &'static str,
}

pub type Result<T> = std::result::Result<T, AppError>;

impl AppError {
    pub fn new(message: impl Into<String>, code: &'static str) -> Self {
        Self {
            message: message.into(),
            code,
        }
    }

    pub fn invalid_arguments(message: impl Into<String>) -> Self {
        Self::new(message, "INVALID_IPC_ARGUMENTS")
    }
}

impl fmt::Display for AppError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for AppError {}

impl serde::Serialize for AppError {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.message)
    }
}

impl From<String> for AppError {
    fn from(message: String) -> Self {
        Self::new(message, "")
    }
}

impl From<&str> for AppError {
    fn from(message: &str) -> Self {
        Self::new(message, "")
    }
}

macro_rules! from_error {
    ($($kind:ty),*) => { $(impl From<$kind> for AppError {
        fn from(error: $kind) -> Self { Self::new(error.to_string(), "") }
    })* };
}
from_error!(
    std::io::Error,
    serde_json::Error,
    tauri::Error,
    image::ImageError,
    arboard::Error
);
