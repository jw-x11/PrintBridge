//! Installing and running as a Windows service.

use std::env;
use std::ffi::OsString;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use tokio::sync::watch;
use tracing::{error, info};
use windows_service::service::{
    ServiceAccess, ServiceControl, ServiceControlAccept, ServiceErrorControl, ServiceExitCode,
    ServiceInfo, ServiceStartType, ServiceState, ServiceStatus, ServiceType,
};
use windows_service::service_control_handler::{self, ServiceControlHandlerResult};
use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};
use windows_service::{define_windows_service, service_dispatcher};

use crate::app;
use crate::config::Config;

const DISPLAY_NAME: &str = "PC Print Server";
const OWN_PROCESS: ServiceType = ServiceType::OWN_PROCESS;

/// Registers the service to start with Windows. `config_path` must be absolute.
pub fn install(config: &Config, config_path: &Path) -> Result<()> {
    let manager = ServiceManager::local_computer(
        None::<&str>,
        ServiceManagerAccess::CONNECT | ServiceManagerAccess::CREATE_SERVICE,
    )
    .context("cannot manage services; run this from an administrator terminal")?;
    let info = ServiceInfo {
        name: config.service_name.clone().into(),
        display_name: DISPLAY_NAME.into(),
        service_type: OWN_PROCESS,
        start_type: ServiceStartType::AutoStart,
        error_control: ServiceErrorControl::Normal,
        executable_path: env::current_exe()?,
        launch_arguments: vec!["service".into(), "--config".into(), config_path.into()],
        dependencies: vec![],
        // Set afterwards in services.msc, so that this program never handles a
        // password. The service refuses to run until then.
        account_name: None,
        account_password: None,
    };
    let service = manager
        .create_service(&info, ServiceAccess::CHANGE_CONFIG)
        .context("cannot create the service")?;
    service.set_description("Lets phones and computers on this network print.")?;

    println!("Installed the service \"{}\".", config.service_name);
    println!("Before starting it, choose the account it runs as:");
    println!("  1. Run services.msc and open \"{DISPLAY_NAME}\".");
    println!("  2. On the Log On tab, pick \"This account\" and enter a normal user account.");
    println!("  3. Apply, then press Start on the General tab.");
    Ok(())
}

/// Stops the service if it is running and removes it.
pub fn uninstall(name: &str) -> Result<()> {
    let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)?;
    let service = manager
        .open_service(
            name,
            ServiceAccess::QUERY_STATUS | ServiceAccess::STOP | ServiceAccess::DELETE,
        )
        .context(
            "cannot open the service; is it installed, and is this an administrator terminal?",
        )?;
    if service.query_status()?.current_state != ServiceState::Stopped {
        service.stop().context("cannot stop the service")?;
    }
    service.delete().context("cannot remove the service")?;
    println!("Removed the service \"{name}\".");
    Ok(())
}

define_windows_service!(ffi_service_main, service_main);

/// Hands this process to the service control manager. Only works when Windows
/// started it as a service.
pub fn dispatch(name: &str) -> Result<()> {
    service_dispatcher::start(name, ffi_service_main)
        .context("the \"service\" command is for Windows to use; try \"run\"")
}

fn service_main(_arguments: Vec<OsString>) {
    // Nothing can be returned to Windows here, so failures are only logged.
    if let Err(problem) = run_service() {
        error!("{problem:#}");
    }
}

fn run_service() -> Result<()> {
    let (path, config) = app::load_config()?;
    let (stop, stopping) = watch::channel(false);
    let stop = Arc::new(stop);

    let handler = {
        let stop = stop.clone();
        move |control| match control {
            ServiceControl::Stop | ServiceControl::Shutdown => {
                let _ = stop.send(true);
                ServiceControlHandlerResult::NoError
            }
            ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
            _ => ServiceControlHandlerResult::NotImplemented,
        }
    };
    let status = service_control_handler::register(&config.service_name, handler)?;
    let report = move |state, accepted, exit_code| {
        status.set_service_status(ServiceStatus {
            service_type: OWN_PROCESS,
            current_state: state,
            controls_accepted: accepted,
            exit_code: ServiceExitCode::Win32(exit_code),
            checkpoint: 0,
            wait_hint: Duration::from_secs(10),
            process_id: None,
        })
    };

    let accepted = ServiceControlAccept::STOP | ServiceControlAccept::SHUTDOWN;
    report(ServiceState::StartPending, ServiceControlAccept::empty(), 0)?;
    let result = refuse_system_account().and_then(|()| {
        let runtime = tokio::runtime::Runtime::new()?;
        runtime.block_on(app::serve(path, config, stopping, || {
            if let Err(problem) = report(ServiceState::Running, accepted, 0) {
                error!("cannot report that the service started: {problem}");
            }
        }))
    });
    info!("service stopped");
    let exit_code = u32::from(result.is_err());
    report(
        ServiceState::Stopped,
        ServiceControlAccept::empty(),
        exit_code,
    )?;
    result
}

/// The system account can do anything on the PC, which is too much for a program
/// that opens files sent over the network. It also cannot see a user's printers.
fn refuse_system_account() -> Result<()> {
    let profile = env::var("USERPROFILE").unwrap_or_default();
    if is_system_profile(&profile) {
        bail!("set the service to run as a normal user account (services.msc, Log On tab)");
    }
    Ok(())
}

fn is_system_profile(profile: &str) -> bool {
    profile
        .to_ascii_lowercase()
        .ends_with(r"config\systemprofile")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognises_the_system_account() {
        assert!(is_system_profile(
            r"C:\Windows\System32\Config\systemprofile"
        ));
        assert!(!is_system_profile(r"C:\Users\someone"));
    }
}
