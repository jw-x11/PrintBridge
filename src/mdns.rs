//! Announces the printer on the local network (DNS-SD over mDNS), which is how
//! phones and computers find it.

use std::time::Duration;

use anyhow::{Context, Result};
use mdns_sd::{IfKind, ServiceDaemon, ServiceInfo};

use crate::printer::{DOCUMENT_FORMATS, URF_SUPPORTED};

/// What AirPrint and IPP Everywhere clients browse for. Each is announced by its
/// own responder, because one registration can carry only one subtype.
const SERVICE_TYPES: [&str; 2] = [
    "_universal._sub._ipp._tcp.local.",
    "_print._sub._ipp._tcp.local.",
];

/// What is announced about the printer.
pub struct Announcement {
    /// Name shown in print dialogs.
    pub instance: String,
    /// The PC's name, used to build a host name of our own.
    pub computer: String,
    pub port: u16,
    /// Port of the web upload page.
    pub web_port: u16,
    pub uuid: String,
    pub color: bool,
    pub duplex: bool,
}

impl Announcement {
    /// The TXT record, as defined by Apple's Bonjour Printing specification.
    fn properties(&self) -> Vec<(&'static str, String)> {
        let flag = |on| if on { "T" } else { "F" }.to_string();
        let formats: Vec<&str> = DOCUMENT_FORMATS
            .iter()
            .filter(|format| **format != "application/octet-stream")
            .copied()
            .collect();
        let mut urf = URF_SUPPORTED.join(",");
        if self.duplex {
            urf.push_str(",DM1");
        }
        vec![
            ("URF", urf),
            ("txtvers", "1".into()),
            ("qtotal", "1".into()),
            (
                "adminurl",
                format!(
                    "http://{}:{}/",
                    self.host_name().trim_end_matches('.'),
                    self.web_port
                ),
            ),
            ("rp", "ipp/print".into()),
            ("ty", self.instance.clone()),
            ("product", "(PC Print Server)".into()),
            ("pdl", formats.join(",")),
            ("UUID", self.uuid.clone()),
            ("Color", flag(self.color)),
            ("Duplex", flag(self.duplex)),
        ]
    }

    /// A name that does not clash with the one Windows itself announces.
    fn host_name(&self) -> String {
        let computer: String = self
            .computer
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
            .take(50)
            .collect();
        format!("pcprint-{}.local.", computer.to_ascii_lowercase())
    }

    fn service_info(&self, service_type: &str) -> Result<ServiceInfo> {
        let properties = self.properties();
        let properties: Vec<(&str, &str)> = properties
            .iter()
            .map(|(key, value)| (*key, value.as_str()))
            .collect();
        let info = ServiceInfo::new(
            service_type,
            &self.instance,
            &self.host_name(),
            "",
            self.port,
            properties.as_slice(),
        )?;
        // The library keeps the addresses up to date.
        Ok(info.enable_addr_auto())
    }
}

/// The announcement stays up until this is dropped.
pub struct Advertiser {
    daemons: Vec<(ServiceDaemon, String)>,
}

impl Advertiser {
    pub fn start(announcement: &Announcement) -> Result<Self> {
        let mut advertiser = Self {
            daemons: Vec::new(),
        };
        for service_type in SERVICE_TYPES {
            let daemon = ServiceDaemon::new().context("cannot start mDNS")?;
            // The server listens on IPv4 only.
            daemon.disable_interface(IfKind::IPv6)?;
            let info = announcement.service_info(service_type)?;
            let name = info.get_fullname().to_string();
            daemon.register(info)?;
            advertiser.daemons.push((daemon, name));
        }
        Ok(advertiser)
    }
}

impl Drop for Advertiser {
    /// Tells the network the printer is gone, so it leaves print dialogs.
    fn drop(&mut self) {
        let wait = Duration::from_secs(1);
        for (daemon, name) in &self.daemons {
            if let Ok(done) = daemon.unregister(name) {
                let _ = done.recv_timeout(wait);
            }
            if let Ok(done) = daemon.shutdown() {
                let _ = done.recv_timeout(wait);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use mdns_sd::ServiceEvent;
    use std::time::Instant;

    use super::*;

    fn announcement() -> Announcement {
        Announcement {
            instance: "PC Print Server test".into(),
            computer: "My PC_1".into(),
            port: 631,
            web_port: 8080,
            uuid: "1234".into(),
            color: true,
            duplex: false,
        }
    }

    #[test]
    fn describes_the_printer() {
        let properties = announcement().properties();
        let value = |key| {
            let found = properties.iter().find(|p| p.0 == key);
            found.map(|p| p.1.as_str())
        };
        assert_eq!(value("rp"), Some("ipp/print"));
        assert!(
            value("pdl")
                .unwrap()
                .starts_with("application/pdf,image/jpeg")
        );
        assert_eq!((value("Color"), value("Duplex")), (Some("T"), Some("F")));
        assert_eq!(announcement().host_name(), "pcprint-mypc1.local.");
        for service_type in SERVICE_TYPES {
            let info = announcement().service_info(service_type).unwrap();
            assert!(info.get_subtype().is_some());
        }
    }

    /// Uses the real network: `cargo test -- --ignored`.
    #[test]
    #[ignore = "needs multicast on the local network"]
    fn can_be_browsed() {
        // Dots, spaces and other scripts are what a typed name may hold.
        let mut named = announcement();
        named.instance = "PC Print Server test 2.0 办公室".into();
        let _advertiser = Advertiser::start(&named).unwrap();
        let browser = ServiceDaemon::new().unwrap();
        for service_type in SERVICE_TYPES.into_iter().chain(["_ipp._tcp.local."]) {
            let events = browser.browse(service_type).unwrap();
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                let event = events
                    .recv_deadline(deadline)
                    .unwrap_or_else(|_| panic!("{service_type} was not found"));
                if let ServiceEvent::ServiceResolved(service) = event
                    && service.fullname.starts_with("PC Print Server test ")
                {
                    assert_eq!(service.port, 631);
                    println!("{service_type}: {}", service.fullname);
                    break;
                }
            }
            browser.stop_browse(service_type).unwrap();
        }
    }
}
