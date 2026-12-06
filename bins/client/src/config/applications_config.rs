use anyhow::{Ok, Result, anyhow};
use getset::Getters;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs;
use std::path::PathBuf;

#[derive(Debug, Clone, Deserialize, Serialize, Getters)]
#[serde(rename_all = "snake_case")]
pub struct ApplicationsConfig {
    #[getset(get = "pub")]
    defaults: ApplicationDefaults,
    #[serde(rename = "application", default)]
    #[getset(get = "pub")]
    applications: Vec<Application>,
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
        method: Option<String>,
        accepted_status_codes: Option<Vec<String>>,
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

impl ApplicationsConfig {
    pub fn load_from_path(file_path: &PathBuf) -> Result<ApplicationsConfig> {
        let raw = fs::read_to_string(file_path)?;
        let applications_config = toml::from_str::<ApplicationsConfig>(&raw)?;
        Self::validate_config(&applications_config)?;
        Ok(applications_config)
    }

    fn validate_config(applications_config: &ApplicationsConfig) -> Result<()> {
        let defaults = &applications_config.defaults;
        Self::validate_timing(defaults.interval_secs, defaults.timeout_secs, "defaults")?;

        let mut slugs = HashSet::new();
        for app in &applications_config.applications {
            if app.slug.trim().is_empty() {
                return Err(anyhow!("Application '{}' needs a non-empty slug", app.name));
            }
            if !slugs.insert(app.slug.as_str()) {
                return Err(anyhow!("Duplicate application slug '{}'", app.slug));
            }

            Self::validate_timing(
                app.interval_secs.unwrap_or(defaults.interval_secs),
                app.timeout_secs.unwrap_or(defaults.timeout_secs),
                &app.slug,
            )?;

            if let ApplicationCheck::Http {
                accepted_status_codes: Some(codes),
                ..
            } = &app.check
            {
                for code in codes {
                    Self::validate_status_code_range(code, &app.slug)?;
                }
            }
        }

        Ok(())
    }

    fn validate_timing(interval_secs: u32, timeout_secs: u32, context: &str) -> Result<()> {
        if interval_secs == 0 {
            return Err(anyhow!(
                "[{context}] interval_secs needs to be bigger than 0"
            ));
        }
        if timeout_secs >= interval_secs {
            return Err(anyhow!(
                "[{context}] timeout_secs ({timeout_secs}) needs to be smaller than interval_secs ({interval_secs})"
            ));
        }
        Ok(())
    }

    fn validate_status_code_range(code: &str, context: &str) -> Result<()> {
        let parse = |s: &str| {
            s.trim()
                .parse::<u16>()
                .ok()
                .filter(|c| (100..=599).contains(c))
                .ok_or_else(|| anyhow!("[{context}] invalid status code '{code}'"))
        };

        match code.split_once('-') {
            Some((start, end)) => {
                if parse(start)? > parse(end)? {
                    return Err(anyhow!(
                        "[{context}] status code range '{code}' is reversed"
                    ));
                }
            }
            None => {
                parse(code)?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use crate::config::applications_config::{ApplicationCheck, ApplicationsConfig};
    use std::path::PathBuf;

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
}
