//! What printing a document means.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use tokio::process::Command;

use crate::jobs::{Scale, Ticket};
use crate::raster;

/// A print that takes longer than this is assumed to be stuck, for instance on
/// a dialog box nobody can see.
const PRINT_TIMEOUT: Duration = Duration::from_secs(10 * 60);

pub enum Backend {
    /// Prints nothing; the document stays in the spool folder.
    Save,
    /// Prints with SumatraPDF, which handles both PDF files and images.
    Sumatra {
        program: PathBuf,
        /// Empty means the Windows default printer.
        printer: String,
    },
}

impl Backend {
    /// Prints `document`. Dropping the returned future stops the print program,
    /// but not pages Windows has already taken into its queue.
    pub async fn print(&self, document: &Path, ticket: &Ticket) -> Result<()> {
        // SumatraPDF cannot read raster documents, so they are converted.
        let converted = convert_raster(document).await?;
        let Self::Sumatra { program, printer } = self else {
            // A dry run keeps the PDF, to show what would have been printed.
            tracing::info!("dry run: would print with {}", print_settings(ticket));
            return Ok(());
        };
        let _cleanup = converted.as_deref().map(RemoveOnDrop);
        let document = converted.as_deref().unwrap_or(document);
        let mut command = Command::new(program);
        command
            .args(sumatra_arguments(printer, ticket, document))
            .kill_on_drop(true);
        let status = tokio::time::timeout(PRINT_TIMEOUT, command.status())
            .await
            .context("SumatraPDF took too long and was stopped")?
            .with_context(|| format!("cannot run {}", program.display()))?;
        ensure!(
            status.success(),
            "SumatraPDF could not print ({status}); check the printer name"
        );
        Ok(())
    }
}

/// Writes a PDF next to a raster document and returns its path, or `None` if
/// the document needs no conversion.
async fn convert_raster(document: &Path) -> Result<Option<PathBuf>> {
    let is_raster = document
        .extension()
        .is_some_and(|extension| extension == "urf" || extension == "pwg");
    if !is_raster {
        return Ok(None);
    }
    let source = document.to_path_buf();
    let pdf = tokio::task::spawn_blocking(move || -> Result<Vec<u8>> {
        let data = std::fs::read(source).context("cannot read the document")?;
        raster::to_pdf(&data)
    })
    .await??;
    // Written only after the wait, so a canceled job leaves no file behind.
    let target = document.with_extension("converted.pdf");
    std::fs::write(&target, pdf).context("cannot save the converted document")?;
    Ok(Some(target))
}

struct RemoveOnDrop<'a>(&'a Path);

impl Drop for RemoveOnDrop<'_> {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(self.0);
    }
}

fn sumatra_arguments(printer: &str, ticket: &Ticket, document: &Path) -> Vec<OsString> {
    let mut arguments: Vec<OsString> = if printer.is_empty() {
        vec!["-print-to-default".into()]
    } else {
        vec!["-print-to".into(), printer.into()]
    };
    arguments.push("-silent".into());
    arguments.push("-print-settings".into());
    arguments.push(print_settings(ticket).into());
    arguments.push(document.into());
    arguments
}

/// The value of SumatraPDF's `-print-settings` option.
fn print_settings(ticket: &Ticket) -> String {
    let scale = match ticket.scale {
        Scale::Fit => "fit",
        Scale::Shrink => "shrink",
        Scale::ActualSize => "noscale",
    };
    let mut settings = vec![scale.to_string(), format!("{}x", ticket.copies)];
    match ticket.color {
        Some(true) => settings.push("color".into()),
        Some(false) => settings.push("monochrome".into()),
        None => {}
    }
    settings.push(
        match ticket.sides.as_deref() {
            Some("two-sided-long-edge") => "duplexlong",
            Some("two-sided-short-edge") => "duplexshort",
            _ => "simplex",
        }
        .into(),
    );
    match ticket.paper.as_deref() {
        Some("na_letter_8.5x11in") => settings.push("paper=letter".into()),
        Some("iso_a4_210x297mm") => settings.push("paper=A4".into()),
        _ => {}
    }
    // Page ranges are items of the same comma-separated list.
    settings.extend(ticket.pages.clone());
    settings.join(",")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_job_on_the_default_printer() {
        assert_eq!(
            sumatra_arguments("", &Ticket::default(), Path::new("a.pdf")),
            [
                "-print-to-default",
                "-silent",
                "-print-settings",
                "fit,1x,simplex",
                "a.pdf"
            ]
        );
    }

    #[test]
    fn job_settings_become_print_settings() {
        let ticket = Ticket {
            copies: 3,
            color: Some(false),
            sides: Some("two-sided-short-edge".into()),
            paper: Some("iso_a4_210x297mm".into()),
            scale: Scale::ActualSize,
            pages: Some("1-3,5".into()),
        };
        assert_eq!(
            sumatra_arguments("HP LaserJet", &ticket, Path::new("a.pdf")),
            [
                "-print-to",
                "HP LaserJet",
                "-silent",
                "-print-settings",
                "noscale,3x,monochrome,duplexshort,paper=A4,1-3,5",
                "a.pdf"
            ]
        );
    }

    #[tokio::test]
    async fn a_missing_program_is_an_error() {
        let backend = Backend::Sumatra {
            program: "no-such-program.exe".into(),
            printer: String::new(),
        };
        let result = backend.print(Path::new("a.pdf"), &Ticket::default()).await;
        assert!(result.is_err());
    }
}
