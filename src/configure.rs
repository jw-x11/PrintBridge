//! Writes the config file from the answers given in the setup wizard.

use std::env;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};

use crate::config::Config;

/// The settings the wizard asks about.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Answers {
    pub printer_name: String,
    pub color: bool,
    pub duplex: bool,
    pub dry_run: bool,
    pub display_name: String,
    /// `None` keeps what the file has, or the default.
    pub service_name: Option<String>,
    pub web_port: Option<u16>,
    pub cleanup_minutes: Option<u32>,
    /// Folder for the log and received files, when it is not the folder of the
    /// config file.
    pub data_dir: Option<PathBuf>,
}

impl Answers {
    /// Reads `--printer <name> --color <0|1> --duplex <0|1> --dry-run <0|1>
    /// --display-name <name> --service-name <name> --web-port <port>
    /// --data-dir <folder>`. For the yes/no settings,
    /// anything but `1` means no, as an unticked box gives an empty value.
    pub fn parse(arguments: impl IntoIterator<Item = OsString>) -> Result<Self> {
        let mut answers = Self::default();
        let mut arguments = arguments.into_iter();
        while let Some(name) = arguments.next() {
            let value = arguments
                .next()
                .and_then(|value| value.into_string().ok())
                .context("every setting needs a value")?;
            match name.to_str() {
                Some("--printer") => answers.printer_name = value,
                Some("--color") => answers.color = value == "1",
                Some("--duplex") => answers.duplex = value == "1",
                Some("--dry-run") => answers.dry_run = value == "1",
                Some("--display-name") => answers.display_name = value,
                // Collecting the parts drops the `.` that setup adds to the end.
                Some("--data-dir") => {
                    answers.data_dir = Some(Path::new(&value).components().collect());
                }
                Some("--service-name") => answers.service_name = Some(value),
                Some("--web-port") => {
                    answers.web_port = Some(value.parse().context("the web port is not a number")?);
                }
                Some("--cleanup-minutes") => {
                    let minutes = value.parse().context("the cleanup time is not a number")?;
                    answers.cleanup_minutes = Some(minutes);
                }
                _ => bail!("unknown setting {}", name.to_string_lossy()),
            }
        }
        Ok(answers)
    }
}

/// Writes `path`, keeping the other settings of a file already there.
pub fn write(path: &Path, answers: &Answers) -> Result<()> {
    // Setup used to keep the config file in the data folder.
    let earlier = answers
        .data_dir
        .as_ref()
        .map(|dir| dir.join("config.toml"))
        .filter(|earlier| earlier != path && earlier.is_file());
    let mut config = if path.is_file() {
        Config::load(path)?
    } else if let Some(earlier) = &earlier {
        Config::load(earlier)?
    } else {
        Config::default()
    };
    if let Some(data) = &answers.data_dir {
        // A folder the user chose for received files is kept.
        let beside = |dir: &Path| dir.join("spool") == config.spool_dir;
        if config.spool_dir == Path::new("spool")
            || beside(data)
            || path.parent().is_some_and(beside)
        {
            config.spool_dir = data.join("spool");
        }
        config.log_dir.clone_from(data);
    }
    config.printer_name.clone_from(&answers.printer_name);
    config.display_name.clone_from(&answers.display_name);
    config.color = answers.color;
    config.duplex = answers.duplex;
    config.dry_run = answers.dry_run;
    if let Some(installed) = installed_sumatra()? {
        config.sumatra_path = installed;
    }
    if let Some(name) = &answers.service_name {
        config.service_name.clone_from(name);
    }
    if let Some(port) = answers.web_port {
        config.web_port = port;
    }
    if let Some(minutes) = answers.cleanup_minutes {
        config.cleanup_minutes = minutes;
    }
    // A file the server would refuse to load must not be written.
    config.validate()?;

    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)
            .with_context(|| format!("cannot create folder {}", dir.display()))?;
    }
    fs::write(path, render(&config)).with_context(|| format!("cannot write {}", path.display()))?;
    if let Some(earlier) = earlier {
        fs::remove_file(&earlier)
            .with_context(|| format!("cannot remove {}", earlier.display()))?;
    }
    Ok(())
}

/// Deletes the config file and the data folder, when the program is removed and
/// its data is not wanted. Setup runs this with full rights, so it deletes
/// only what it is certain is ours.
pub fn remove_data(config: &Path, data: &Path) -> Result<()> {
    ensure!(
        data.file_name().is_some_and(|name| name == "PrintBridge"),
        "not the data folder: {}",
        data.display()
    );
    if config.file_name().is_some_and(|name| name == "config.toml") && config.is_file() {
        fs::remove_file(config).with_context(|| format!("cannot remove {}", config.display()))?;
    }
    // A link in place of the folder could lead anywhere.
    if fs::symlink_metadata(data).is_ok_and(|found| found.is_dir()) {
        fs::remove_dir_all(data).with_context(|| format!("cannot remove {}", data.display()))?;
    }
    Ok(())
}

/// The copy of SumatraPDF that the installer puts next to the exe.
fn installed_sumatra() -> Result<Option<PathBuf>> {
    let exe = env::current_exe()?;
    let path = exe.with_file_name("SumatraPDF.exe");
    Ok(path.is_file().then_some(path))
}

fn render(config: &Config) -> String {
    let text = |value: &str| toml::Value::String(value.to_string()).to_string();
    let path = |value: &Path| text(&value.to_string_lossy());
    format!(
        "# PrintBridge settings, written by setup. Restart the service after\n\
         # changing them.\n\n\
         printer_name = {}\n\
         display_name = {}\n\
         color = {}\n\
         duplex = {}\n\
         dry_run = {}\n\
         ipp_port = {}\n\
         web_port = {}\n\
         cleanup_minutes = {}\n\
         service_name = {}\n\
         sumatra_path = {}\n\
         spool_dir = {}\n\
         log_dir = {}\n",
        text(&config.printer_name),
        text(&config.display_name),
        config.color,
        config.duplex,
        config.dry_run,
        config.ipp_port,
        config.web_port,
        config.cleanup_minutes,
        text(&config.service_name),
        path(&config.sumatra_path),
        path(&config.spool_dir),
        path(&config.log_dir),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spool::tests::TempDir;

    fn parse(arguments: &[&str]) -> Result<Answers> {
        Answers::parse(arguments.iter().map(OsString::from))
    }

    #[test]
    fn reads_the_wizard_answers() {
        let answers = parse(&[
            "--printer",
            "HP LaserJet",
            "--color",
            "",
            "--duplex",
            "1",
            "--dry-run",
            "0",
        ])
        .unwrap();
        let expected = Answers {
            printer_name: "HP LaserJet".into(),
            color: false,
            duplex: true,
            dry_run: false,
            display_name: String::new(),
            service_name: None,
            web_port: None,
            cleanup_minutes: None,
            data_dir: None,
        };
        assert_eq!(answers, expected);
        let data = parse(&["--data-dir", r"C:\ProgramData\PrintBridge\."]).unwrap();
        assert_eq!(
            data.data_dir.unwrap().as_os_str(),
            r"C:\ProgramData\PrintBridge"
        );
        assert!(parse(&["--web-port", "abc"]).is_err());
        assert!(parse(&["--printer"]).is_err());
        assert!(parse(&["--port", "1"]).is_err());
    }

    #[test]
    fn moves_the_config_out_of_the_data_folder() {
        let dir = TempDir::new();
        let data = dir.join("PrintBridge");
        let earlier = data.join("config.toml");
        fs::create_dir_all(data.join("spool")).unwrap();
        fs::write(&earlier, "ipp_port = 8631").unwrap();
        let path = dir.join("program").join("config.toml");

        let answers = Answers {
            data_dir: Some(data.clone()),
            ..Answers::default()
        };
        write(&path, &answers).unwrap();

        let config = Config::load(&path).unwrap();
        assert_eq!(config.ipp_port, 8631);
        assert_eq!(config.spool_dir, data.join("spool"));
        assert_eq!(config.log_dir, data);
        assert!(!earlier.exists());

        remove_data(&path, &data).unwrap();
        assert!(!path.exists() && !data.exists());
    }

    #[test]
    fn removes_only_a_folder_of_ours() {
        let dir = TempDir::new();
        let other = dir.join("Documents");
        fs::create_dir_all(&other).unwrap();
        assert!(remove_data(&dir.join("config.toml"), &other).is_err());
        assert!(other.exists());
    }

    #[test]
    fn writes_a_config_that_loads_and_keeps_other_settings() {
        let dir = TempDir::new();
        let path = dir.join("new folder").join("config.toml");
        let mut answers = Answers {
            printer_name: r#"Printer "A" \ 2"#.into(),
            color: true,
            duplex: false,
            dry_run: true,
            display_name: "Office 打印机".into(),
            service_name: Some("My Printer".into()),
            web_port: Some(8000),
            cleanup_minutes: Some(90),
            data_dir: None,
        };
        write(&path, &answers).unwrap();
        let written = Config::load(&path).unwrap();
        assert_eq!(written.printer_name, answers.printer_name);
        assert!(written.dry_run);
        assert_eq!(written.display_name, "Office 打印机");
        assert_eq!(written.service_name, "My Printer");
        assert_eq!(written.web_port, 8000);
        assert_eq!(written.cleanup_minutes, 90);

        let changed = fs::read_to_string(&path)
            .unwrap()
            .replace("web_port = 8000", "web_port = 9000");
        fs::write(&path, changed).unwrap();
        answers.dry_run = false;
        answers.web_port = None;
        write(&path, &answers).unwrap();
        let rewritten = Config::load(&path).unwrap();
        assert_eq!(rewritten.web_port, 9000);
        assert!(!rewritten.dry_run);
        assert_eq!(rewritten.spool_dir, written.spool_dir);

        // The IPP port is taken, so this would not load.
        answers.web_port = Some(631);
        assert!(write(&path, &answers).is_err());
    }
}
