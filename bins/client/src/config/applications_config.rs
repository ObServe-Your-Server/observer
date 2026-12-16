use anyhow::{Ok, Result, anyhow};
use getset::Getters;
use open_eye::collector::uptime::collector::HttpProbe;
use reqwest::{Method, Url};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs;
use std::path::PathBuf;

#[derive(Debug, Clone, Deserialize, Serialize, Getters)]
#[serde(rename_all = "snake_case")]
pub struct ApplicationsConfig {
    #[getset(get = "pub")]
    pub defaults: ApplicationDefaults,
    #[serde(rename = "application", default)]
    #[getset(get = "pub")]
    pub applications: Vec<Application>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub struct ApplicationDefaults {
    pub interval_secs: u32,
    pub timeout_secs: u32,
    pub retries: u32,
    pub notify: bool,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub struct Application {
    pub name: String,
    pub slug: String,
    #[serde(flatten)]
    pub check: ApplicationCheck,
    pub interval_secs: Option<u32>,
    pub timeout_secs: Option<u32>,
    pub retries: Option<u32>,
    pub notify: Option<bool>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ApplicationCheck {
    Http {
        url: String,
        method: Option<HttpMethod>,
        accepted_status_codes: Option<Vec<StatusCodeRange>>,
        keyword: Option<String>,
        #[serde(default)]
        invert_keyword: bool,
        #[serde(default)]
        ignore_tls_errors: bool,
        max_redirects: Option<u32>,
    },
    Tcp {
        host: String,
        port: u16,
    },
}

const MIN_INTERVAL_SECS: u32 = 20;
const DEFAULT_MAX_REDIRECTS: u32 = 10;
const DEFAULT_ACCEPTED_STATUS_CODES: (u16, u16) = (200, 299);

/// An inclusive status code range, written as "200-299" or "404" in the config.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(try_from = "String", into = "String")]
pub struct StatusCodeRange(pub u16, pub u16);

impl TryFrom<String> for StatusCodeRange {
    type Error = anyhow::Error;

    fn try_from(code: String) -> Result<Self> {
        let parse = |s: &str| {
            s.trim()
                .parse::<u16>()
                .ok()
                .filter(|c| (100..=599).contains(c))
                .ok_or_else(|| anyhow!("invalid status code '{code}'"))
        };

        let (start, end) = match code.split_once('-') {
            Some((start, end)) => (parse(start)?, parse(end)?),
            None => {
                let c = parse(&code)?;
                (c, c)
            }
        };
        if start > end {
            return Err(anyhow!("status code range '{code}' is reversed"));
        }
        Ok(StatusCodeRange(start, end))
    }
}

impl From<StatusCodeRange> for String {
    fn from(StatusCodeRange(start, end): StatusCodeRange) -> Self {
        if start == end {
            start.to_string()
        } else {
            format!("{start}-{end}")
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(try_from = "String", into = "String")]
pub struct HttpMethod(pub Method);

impl TryFrom<String> for HttpMethod {
    type Error = anyhow::Error;

    fn try_from(method: String) -> Result<Self> {
        let parsed = match method.to_ascii_uppercase().as_str() {
            "GET" => Method::GET,
            "HEAD" => Method::HEAD,
            "POST" => Method::POST,
            "PUT" => Method::PUT,
            "PATCH" => Method::PATCH,
            "DELETE" => Method::DELETE,
            "OPTIONS" => Method::OPTIONS,
            _ => return Err(anyhow!("unsupported HTTP method '{method}'")),
        };
        Ok(HttpMethod(parsed))
    }
}

impl From<HttpMethod> for String {
    fn from(method: HttpMethod) -> Self {
        method.0.to_string()
    }
}

impl Application {
    pub fn target(&self) -> String {
        match &self.check {
            ApplicationCheck::Http { url, .. } => url.clone(),
            ApplicationCheck::Tcp { host, port } => format!("{host}:{port}"),
        }
    }

    pub fn interval_secs(&self, defaults: &ApplicationDefaults) -> u32 {
        self.interval_secs.unwrap_or(defaults.interval_secs)
    }
}

impl ApplicationCheck {
    pub fn http_probe(&self) -> Option<HttpProbe> {
        let ApplicationCheck::Http {
            url,
            method,
            accepted_status_codes,
            keyword,
            invert_keyword,
            ignore_tls_errors,
            max_redirects,
        } = self
        else {
            return None;
        };

        Some(HttpProbe {
            url: url.clone(),
            method: method.as_ref().map_or(Method::GET, |m| m.0.clone()),
            accepted_status_codes: match accepted_status_codes {
                Some(ranges) => ranges.iter().map(|r| (r.0, r.1)).collect(),
                None => vec![DEFAULT_ACCEPTED_STATUS_CODES],
            },
            keyword: keyword.clone(),
            invert_keyword: *invert_keyword,
            ignore_tls_errors: *ignore_tls_errors,
            max_redirects: max_redirects.unwrap_or(DEFAULT_MAX_REDIRECTS),
        })
    }
}

impl ApplicationsConfig {
    pub fn load_from_path(file_path: &PathBuf) -> Result<ApplicationsConfig> {
        let raw = fs::read_to_string(file_path)?;
        let applications_config = toml::from_str::<ApplicationsConfig>(&raw)?;
        Self::validate_config(&applications_config)?;
        Ok(applications_config)
    }

    pub fn application(&self, slug: &str) -> Option<&Application> {
        self.applications.iter().find(|app| app.slug == slug)
    }

    fn validate_config(applications_config: &ApplicationsConfig) -> Result<()> {
        let defaults = &applications_config.defaults;
        Self::validate_timing(defaults.interval_secs, defaults.timeout_secs, "defaults")?;

        let mut slugs = HashSet::new();
        for app in &applications_config.applications {
            Self::validate_slug(&app.slug, &app.name)?;
            if !slugs.insert(app.slug.as_str()) {
                return Err(anyhow!("Duplicate application slug '{}'", app.slug));
            }

            Self::validate_timing(
                app.interval_secs.unwrap_or(defaults.interval_secs),
                app.timeout_secs.unwrap_or(defaults.timeout_secs),
                &app.slug,
            )?;

            if let ApplicationCheck::Http { url, .. } = &app.check {
                Self::validate_http_url(url, &app.slug)?;
            }
        }

        Ok(())
    }

    fn validate_timing(interval_secs: u32, timeout_secs: u32, context: &str) -> Result<()> {
        if interval_secs < MIN_INTERVAL_SECS {
            return Err(anyhow!(
                "[{context}] interval_secs ({interval_secs}) needs to be at least {MIN_INTERVAL_SECS}"
            ));
        }
        if timeout_secs >= interval_secs {
            return Err(anyhow!(
                "[{context}] timeout_secs ({timeout_secs}) needs to be smaller than interval_secs ({interval_secs})"
            ));
        }
        Ok(())
    }

    // The slug ends up in watch-tower URLs, so keep it URL-safe.
    fn validate_slug(slug: &str, name: &str) -> Result<()> {
        if slug.is_empty()
            || !slug
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        {
            return Err(anyhow!(
                "Application '{name}' needs a non-empty slug of [a-z0-9-], got '{slug}'"
            ));
        }
        Ok(())
    }

    fn validate_http_url(url: &str, context: &str) -> Result<()> {
        let parsed =
            Url::parse(url).map_err(|e| anyhow!("[{context}] invalid url '{url}': {e}"))?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(anyhow!("[{context}] url '{url}' needs to be http or https"));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use crate::config::applications_config::{ApplicationCheck, ApplicationsConfig};
    use std::path::PathBuf;

    const DEFAULTS: &str =
        "[defaults]\ninterval_secs = 30\ntimeout_secs = 10\nretries = 0\nnotify = true\n";

    fn parse(apps: &str) -> anyhow::Result<ApplicationsConfig> {
        let config = toml::from_str::<ApplicationsConfig>(&format!("{DEFAULTS}{apps}"))?;
        ApplicationsConfig::validate_config(&config)?;
        Ok(config)
    }

    fn http_app(extra: &str) -> String {
        format!(
            "[[application]]\nname = \"a\"\nslug = \"a\"\ntype = \"http\"\nurl = \"https://example.com\"\n{extra}"
        )
    }

    #[test]
    fn load_example_config() {
        let path =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../applications.toml.example");
        let config = ApplicationsConfig::load_from_path(&path).unwrap();

        assert_eq!(config.applications().len(), 2);
        assert!(matches!(
            config.applications()[0].check,
            ApplicationCheck::Http { .. }
        ));
        assert!(matches!(
            config.applications()[1].check,
            ApplicationCheck::Tcp { port: 5432, .. }
        ));
    }

    #[test]
    fn http_probe_applies_defaults_and_parses_ranges() {
        let config = parse(&http_app(
            "accepted_status_codes = [\"200-299\", \"404\"]\n",
        ))
        .unwrap();
        let probe = config.applications()[0].check.http_probe().unwrap();
        assert_eq!(probe.accepted_status_codes, vec![(200, 299), (404, 404)]);
        assert_eq!(probe.method, reqwest::Method::GET);
        assert_eq!(probe.max_redirects, 10);

        let config = parse(&http_app("method = \"head\"\n")).unwrap();
        let probe = config.applications()[0].check.http_probe().unwrap();
        assert_eq!(probe.accepted_status_codes, vec![(200, 299)]);
        assert_eq!(probe.method, reqwest::Method::HEAD);
    }

    #[test]
    fn rejects_invalid_config() {
        let cases = [
            http_app("accepted_status_codes = [\"299-200\"]\n"),
            http_app("accepted_status_codes = [\"999\"]\n"),
            http_app("method = \"FOO\"\n"),
            http_app("interval_secs = 1\ntimeout_secs = 0\n"),
            http_app("").replace("https://example.com", "ftp://example.com"),
            http_app("").replace("https://example.com", "not a url"),
            http_app("").replace("slug = \"a\"", "slug = \"My App\""),
            http_app("").replace("slug = \"a\"", "slug = \"\""),
        ];
        for case in cases {
            assert!(parse(&case).is_err(), "accepted invalid config:\n{case}");
        }
    }
}
