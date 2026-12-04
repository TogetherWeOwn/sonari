//! Pure catalog primitives: upstream response shapes, normalisation and credential parsing.
//! No I/O here, so everything is unit-testable on the host.

pub mod catalog;
pub mod credentials;
pub mod jobs;
pub mod resolve;
pub mod session;
pub mod tagger;
pub mod tls_trace;
pub mod track_file;

/// Display name for the product, read from configuration (`APP_NAME`).
pub fn app_name(configured: Option<&str>) -> &str {
    match configured {
        Some(name) if !name.trim().is_empty() => name.trim(),
        _ => "Catalog API",
    }
}

#[cfg(test)]
mod tests {
    use super::app_name;

    #[test]
    fn app_name_falls_back_when_unset_or_blank() {
        assert_eq!(app_name(None), "Catalog API");
        assert_eq!(app_name(Some("  ")), "Catalog API");
        assert_eq!(app_name(Some("Example")), "Example");
    }
}
