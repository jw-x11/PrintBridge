//! What printing a document means.

use std::path::Path;

use anyhow::Result;

use crate::jobs::Ticket;

pub enum Backend {
    /// Prints nothing; the document stays in the spool folder.
    Save,
}

impl Backend {
    pub async fn print(&self, _document: &Path, _ticket: &Ticket) -> Result<()> {
        match self {
            Self::Save => Ok(()),
        }
    }
}
