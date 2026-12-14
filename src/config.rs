//! Settings read from a TOML file.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::Deserialize;

/// File names looked for in each search folder, highest priority first.
const FILE_NAMES: [&str; 2] = ["config.local.toml", "config.toml"];

/// A year.
const MAX_CLEANUP_MINUTES: u32 = 365 * 24 * 60;

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// Windows printer to print to. Empty means the Windows default printer.
    pub printer_name: String,
    /// Name phones and computers show for this printer. Empty means
    /// `PrintBridge (<name of the PC>)`.
    pub display_name: String,
    /// TCP port for the IPP server (AirPrint / Mopria).
    pub ipp_port: u16,
    /// TCP port for the web upload page.
    pub web_port: u16,
    /// How often finished jobs and their files are cleared, in minutes.
    pub cleanup_minutes: u32,
    /// Name the Windows service is registered under.
    pub service_name: String,
    /// SumatraPDF executable. A relative path is relative to the config file.
    pub sumatra_path: PathBuf,
    /// Folder for received documents. A relative path is relative to the config
    /// file.
    pub spool_dir: PathBuf,
    /// Folder for the log file. Empty means the folder of the config file.
    pub log_dir: PathBuf,
    /// Save documents without printing them.
    pub dry_run: bool,
    /// Whether the printer can print in color.
    pub color: bool,
    /// Whether the printer can print on both sides by itself.
    pub duplex: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            printer_name: String::new(),
            display_name: String::new(),
            ipp_port: 631,
            web_port: 9080,
            cleanup_minutes: 24 * 60,
            service_name: "PrintBridge".into(),
            sumatra_path: "SumatraPDF-3.6.1-64/SumatraPDF-3.6.1-64.exe".into(),
            spool_dir: "spool".into(),
            log_dir: PathBuf::new(),
            dry_run: false,
            color: true,
            duplex: false,
        }
    }
}

impl Config {
    /// Reads and checks the config file at `path`.
    pub fn load(path: &Path) -> Result<Self> {
        let text = fs::read_to_string(path)
            .with_context(|| format!("cannot read config file {}", path.display()))?;
        let dir = path.parent().unwrap_or(Path::new("."));
        Self::parse(&text, dir).with_context(|| format!("bad config file {}", path.display()))
    }

    fn parse(text: &str, dir: &Path) -> Result<Self> {
        let mut config: Self = toml::from_str(text)?;
        config.validate()?;
        // `join` keeps a path unchanged when it is already absolute.
        config.sumatra_path = dir.join(&config.sumatra_path);
        config.spool_dir = dir.join(&config.spool_dir);
        if !config.log_dir.as_os_str().is_empty() {
            config.log_dir = dir.join(&config.log_dir);
        }
        Ok(config)
    }

    pub fn validate(&self) -> Result<()> {
        if self.ipp_port == 0 || self.web_port == 0 {
            bail!("ports must be between 1 and 65535");
        }
        if !(1..=MAX_CLEANUP_MINUTES).contains(&self.cleanup_minutes) {
            bail!("cleanup_minutes must be between 1 and {MAX_CLEANUP_MINUTES}");
        }
        if self.ipp_port == self.web_port {
            bail!("ipp_port and web_port must be different");
        }
        // The limit is what network discovery allows for a name.
        if self.display_name.len() > 63 || self.display_name.chars().any(char::is_control) {
            bail!("display_name must be at most 63 bytes of ordinary text");
        }
        if self.service_name.trim().is_empty() || self.service_name.contains(['/', '\\']) {
            bail!("service_name must not be empty or contain slashes");
        }
        Ok(())
    }
}

/// Returns the first config file found in `dirs`, searched in order.
pub fn find(dirs: &[PathBuf]) -> Option<PathBuf> {
    dirs.iter()
        .flat_map(|dir| FILE_NAMES.iter().map(move |name| dir.join(name)))
        .find(|path| path.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> Result<Config> {
        Config::parse(text, Path::new("base"))
    }

    #[test]
    fn empty_file_gives_defaults() {
        let config = parse("").unwrap();
        assert_eq!(config.printer_name, "");
        assert_eq!((config.ipp_port, config.web_port), (631, 9080));
        assert_eq!(config.service_name, "PrintBridge");
        assert!(config.sumatra_path.starts_with("base"));
    }

    #[test]
    fn shipped_config_matches_defaults() {
        let shipped = parse(include_str!("../config.toml")).unwrap();
        assert_eq!(shipped, parse("").unwrap());
    }

    #[test]
    fn values_override_defaults() {
        let config = parse("printer_name = \"HP LaserJet\"\nweb_port = 9000").unwrap();
        assert_eq!(config.printer_name, "HP LaserJet");
        assert_eq!(config.web_port, 9000);
        assert_eq!(config.ipp_port, 631);
    }

    #[test]
    fn rejects_bad_values() {
        for text in [
            "ipp_port = 0",
            "web_port = 631",
            "cleanup_minutes = 0",
            "cleanup_minutes = 525601",
            "ipp_port = 70000",
            "service_name = \" \"",
            "display_name = \"a\\nb\"",
            "display_name = \"0123456789012345678901234567890123456789012345678901234567890123\"",
            "service_name = 'a\\b'",
            "printer = \"typo\"",
        ] {
            assert!(parse(text).is_err(), "accepted: {text}");
        }
    }
}
