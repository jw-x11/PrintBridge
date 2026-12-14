//! What the setup wizard cannot do by itself: list the printers, and check the
//! service account before anything is installed.
//!
//! Windows Installer loads this DLL and calls the exported functions.

use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::ptr::{null, null_mut};
use std::time::Duration;

use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, ERROR_SUCCESS, GetLastError, HANDLE,
};
use windows_sys::Win32::Graphics::Printing::{
    EnumPrintersW, GetDefaultPrinterW, PRINTER_ENUM_CONNECTIONS, PRINTER_ENUM_LOCAL,
    PRINTER_INFO_4W,
};
use windows_sys::Win32::Security::{
    LOGON32_LOGON_INTERACTIVE, LOGON32_PROVIDER_DEFAULT, LogonUserW,
};
use windows_sys::Win32::System::ApplicationInstallationAndServicing::{
    INSTALLMESSAGE_USER, MSIHANDLE, MSIMODIFY_INSERT_TEMPORARY, MsiCloseHandle, MsiCreateRecord,
    MsiDatabaseOpenViewW, MsiGetActiveDatabase, MsiGetPropertyW, MsiProcessMessage,
    MsiRecordSetInteger, MsiRecordSetStringW, MsiSetPropertyW, MsiViewExecute, MsiViewModify,
};

use windows_sys::Win32::System::Services::{
    CloseServiceHandle, OpenSCManagerW, OpenServiceW, QUERY_SERVICE_CONFIGW, QueryServiceConfigW,
    SC_MANAGER_CONNECT, SERVICE_QUERY_CONFIG,
};

use windows_sys::Win32::UI::WindowsAndMessaging::{
    IDYES, MB_DEFBUTTON2, MB_ICONQUESTION, MB_YESNO,
};

/// The longest time between cleanups, in minutes: a year.
const MAX_CLEANUP_MINUTES: u32 = 365 * 24 * 60;

/// Longest printer name, in bytes: what network discovery allows.
const MAX_DISPLAY_NAME: usize = 63;

/// The server's printing port; the wizard does not offer to change it.
const IPP_PORT: u16 = 631;

/// A string as Windows wants it.
fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

/// # Safety
/// `pointer` must point to a string ending in a zero.
unsafe fn from_wide(pointer: *const u16) -> String {
    let mut length = 0;
    unsafe {
        while *pointer.add(length) != 0 {
            length += 1;
        }
        String::from_utf16_lossy(std::slice::from_raw_parts(pointer, length))
    }
}

fn property(install: MSIHANDLE, name: &str) -> String {
    let name = wide(name);
    let mut buffer = vec![0_u16; 1024];
    let mut length = buffer.len() as u32;
    let result =
        unsafe { MsiGetPropertyW(install, name.as_ptr(), buffer.as_mut_ptr(), &mut length) };
    if result != ERROR_SUCCESS {
        return String::new();
    }
    String::from_utf16_lossy(&buffer[..length as usize])
}

fn set_property(install: MSIHANDLE, name: &str, value: &str) {
    unsafe { MsiSetPropertyW(install, wide(name).as_ptr(), wide(value).as_ptr()) };
}

/// The printers this user can print to, in name order.
pub fn printers() -> Vec<String> {
    let flags = PRINTER_ENUM_LOCAL | PRINTER_ENUM_CONNECTIONS;
    let (mut needed, mut count) = (0, 0);
    // The first call only says how much room the list takes.
    unsafe { EnumPrintersW(flags, null(), 4, null_mut(), 0, &mut needed, &mut count) };
    if needed == 0 {
        return Vec::new();
    }
    // u64 elements, so the structures inside are properly aligned.
    let mut buffer = vec![0_u64; (needed as usize).div_ceil(8)];
    let size = needed;
    let listed = unsafe {
        EnumPrintersW(
            flags,
            null(),
            4,
            buffer.as_mut_ptr().cast(),
            size,
            &mut needed,
            &mut count,
        )
    };
    if listed == 0 {
        return Vec::new();
    }
    let entries = unsafe {
        std::slice::from_raw_parts(buffer.as_ptr().cast::<PRINTER_INFO_4W>(), count as usize)
    };
    let mut names: Vec<String> = entries
        .iter()
        .map(|entry| unsafe { from_wide(entry.pPrinterName) })
        .collect();
    names.sort();
    names
}

fn default_printer() -> Option<String> {
    let mut buffer = vec![0_u16; 512];
    let mut length = buffer.len() as u32;
    let found = unsafe { GetDefaultPrinterW(buffer.as_mut_ptr(), &mut length) };
    (found != 0).then(|| unsafe { from_wide(buffer.as_ptr()) })
}

/// Adds the installed printers to the wizard's list and picks one.
#[unsafe(no_mangle)]
pub extern "system" fn FillPrinters(install: MSIHANDLE) -> u32 {
    let names = printers();
    let query = wide("SELECT * FROM `ComboBox`");
    unsafe {
        let database = MsiGetActiveDatabase(install);
        let mut view = 0;
        if MsiDatabaseOpenViewW(database, query.as_ptr(), &mut view) == ERROR_SUCCESS {
            MsiViewExecute(view, 0);
            for (order, name) in (1..).zip(&names) {
                // Property, order, value, text shown.
                let record = MsiCreateRecord(4);
                MsiRecordSetStringW(record, 1, wide("PRINTER_NAME").as_ptr());
                MsiRecordSetInteger(record, 2, order);
                MsiRecordSetStringW(record, 3, wide(name).as_ptr());
                MsiRecordSetStringW(record, 4, wide(name).as_ptr());
                MsiViewModify(view, MSIMODIFY_INSERT_TEMPORARY, record);
                MsiCloseHandle(record);
            }
            MsiCloseHandle(view);
        }
        MsiCloseHandle(database);
    }

    // Keeps the choice from last time if that printer is still there.
    if !names.contains(&property(install, "PRINTER_NAME")) {
        let choice = default_printer().or_else(|| names.first().cloned());
        set_property(install, "PRINTER_NAME", &choice.unwrap_or_default());
    }
    ERROR_SUCCESS
}

/// Splits what was typed into domain and user. The domain is empty for an
/// account of this computer.
fn split_account(typed: &str, computer: &str) -> Option<(String, String)> {
    let typed = typed.trim();
    let (domain, user) = typed.split_once('\\').unwrap_or((".", typed));
    let local = domain == "." || domain.eq_ignore_ascii_case(computer);
    let domain = if local { "" } else { domain };
    (!user.is_empty() && !user.contains('\\')).then(|| (domain.to_string(), user.to_string()))
}

/// Whether the password lets this account sign in.
///
/// It signs in as if at the keyboard, because a network sign-in can quietly
/// succeed as the Guest account, whatever was typed.
fn password_is_right(domain: &str, user: &str, password: &str) -> bool {
    let domain = wide(if domain.is_empty() { "." } else { domain });
    // An address such as name@example.com carries its own domain.
    let domain = if user.contains('@') {
        null()
    } else {
        domain.as_ptr()
    };
    let mut password = wide(password);
    let mut token: HANDLE = null_mut();
    let signed_in = unsafe {
        LogonUserW(
            wide(user).as_ptr(),
            domain,
            password.as_ptr(),
            LOGON32_LOGON_INTERACTIVE,
            LOGON32_PROVIDER_DEFAULT,
            &mut token,
        )
    };
    password.fill(0);
    if signed_in != 0 {
        unsafe { CloseHandle(token) };
    }
    signed_in != 0
}

/// Fills in the account properties for the choice in `ACCOUNT_KIND`, checking
/// `SERVICE_USER` and `SERVICE_PASSWORD` for a user account. Sets
/// `ACCOUNT_ERROR` to what is wrong, or clears it.
#[unsafe(no_mangle)]
pub extern "system" fn ValidateAccount(install: MSIHANDLE) -> u32 {
    if property(install, "ACCOUNT_KIND") == "builtin" {
        // A built-in account: no password, and nothing to check.
        set_property(install, "SERVICE_ACCOUNT", r"NT AUTHORITY\LocalService");
        set_property(install, "ACCOUNT_DOMAIN", "NT AUTHORITY");
        set_property(install, "ACCOUNT_USER", "LocalService");
        set_property(install, "SERVICE_PASSWORD", "");
        set_property(install, "ACCOUNT_ERROR", "");
        return ERROR_SUCCESS;
    }
    let typed = property(install, "SERVICE_USER");
    let password = property(install, "SERVICE_PASSWORD");
    let computer = property(install, "ComputerName");

    let error = match split_account(&typed, &computer) {
        None => "Enter the account as a user name, such as .\\name.",
        Some(_) if password.is_empty() => {
            "Enter the password. A service cannot use an account without one."
        }
        Some((domain, user)) if !password_is_right(&domain, &user, &password) => {
            "Windows did not accept that user name and password. Use the account's \
             password, not a PIN."
        }
        Some((domain, user)) => {
            let prefix = if domain.is_empty() { "." } else { &domain };
            let account = if user.contains('@') {
                user.clone()
            } else {
                format!("{prefix}\\{user}")
            };
            set_property(install, "SERVICE_ACCOUNT", &account);
            set_property(install, "ACCOUNT_DOMAIN", &domain);
            set_property(install, "ACCOUNT_USER", &user);
            ""
        }
    };
    set_property(install, "ACCOUNT_ERROR", error);
    ERROR_SUCCESS
}

/// What is wrong with a service name, if anything.
fn service_name_problem(name: &str) -> Option<&'static str> {
    let allowed = |c: char| c.is_ascii_alphanumeric() || " -_.".contains(c);
    if name.is_empty() || name.len() > 80 || !name.chars().all(allowed) {
        return Some(
            "For the service name use up to 80 letters, digits, spaces, dots, \
             hyphens or underscores.",
        );
    }
    // Setup would take over, and later delete, another program's service.
    taken_by_another_program(name)
        .then_some("Another program already has a service with that name.")
}

/// What is wrong with a printer name, if anything. Empty is fine.
fn display_name_problem(name: &str) -> Option<&'static str> {
    if name.len() > MAX_DISPLAY_NAME {
        return Some(
            "The printer name is too long. Use at most 63 letters, or about 21 Chinese characters.",
        );
    }
    // These would break the command that writes the settings.
    let breaks = |c: char| c.is_control() || "\"\\[]".contains(c);
    name.chars()
        .any(breaks)
        .then_some("The printer name cannot contain quotes, backslashes or square brackets.")
}

/// Whether a service of this name exists and is not this server.
fn taken_by_another_program(name: &str) -> bool {
    unsafe {
        let manager = OpenSCManagerW(null(), null(), SC_MANAGER_CONNECT);
        if manager.is_null() {
            return false;
        }
        let service = OpenServiceW(manager, wide(name).as_ptr(), SERVICE_QUERY_CONFIG);
        let taken = if service.is_null() {
            // Not being allowed to look means that it is there.
            GetLastError() == ERROR_ACCESS_DENIED
        } else {
            // u64 elements, so the structure inside is properly aligned.
            let mut buffer = [0_u64; 1024];
            let mut needed = 0;
            let size = size_of_val(&buffer) as u32;
            let config = buffer.as_mut_ptr().cast::<QUERY_SERVICE_CONFIGW>();
            let ours = QueryServiceConfigW(service, config, size, &mut needed) != 0
                && from_wide((*config).lpBinaryPathName).contains("printbridge.exe");
            CloseServiceHandle(service);
            !ours
        };
        CloseServiceHandle(manager);
        taken
    }
}

/// Whether some program on this PC is already listening on the port. It only
/// tries to connect, as listening would bring up a firewall prompt.
fn port_in_use(port: u16) -> bool {
    let address = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    TcpStream::connect_timeout(&address, Duration::from_millis(500)).is_ok()
}

/// The web port to install with, or what is wrong with what was typed.
/// `own_port` is the one an installed copy of this server is using.
fn web_port(typed: &str, own_port: Option<u16>) -> Result<u16, &'static str> {
    let port = typed
        .trim()
        .parse::<u16>()
        .ok()
        .filter(|port| *port > 0)
        .ok_or("The web page port must be a number from 1 to 65535.")?;
    if port == IPP_PORT {
        return Err("Port 631 is used for printing. Choose another for the web page.");
    }
    if Some(port) != own_port && port_in_use(port) {
        return Err("Another program on this PC is using that port. Choose another.");
    }
    Ok(port)
}

/// The minutes between cleanups, or what is wrong with what was typed.
fn cleanup_minutes(typed: &str) -> Result<u32, &'static str> {
    typed
        .trim()
        .parse::<u32>()
        .ok()
        .filter(|minutes| (1..=MAX_CLEANUP_MINUTES).contains(minutes))
        .ok_or("The cleanup time must be a whole number of minutes, from 1 to 525600.")
}

/// Checks `DISPLAY_NAME`, `SERVICE_NAME`, `WEB_PORT` and `CLEANUP_MINUTES`, and sets `NAMES_ERROR` to what is
/// wrong or clears it.
#[unsafe(no_mangle)]
pub extern "system" fn ValidateNames(install: MSIHANDLE) -> u32 {
    let name = property(install, "SERVICE_NAME").trim().to_string();
    // When replacing an installed copy, its port is in use by the old server.
    // A copy installed under the earlier name saved its port elsewhere, and ones
    // from before the port could be chosen used 8080.
    let own_port = (!property(install, "WIX_UPGRADE_DETECTED").is_empty()).then(|| {
        ["SAVED_WEB_PORT", "OLD_WEB_PORT"]
            .iter()
            .find_map(|name| property(install, name).parse().ok())
            .unwrap_or(8080)
    });
    let checked = web_port(&property(install, "WEB_PORT"), own_port);

    let shown = property(install, "DISPLAY_NAME").trim().to_string();
    let cleanup = cleanup_minutes(&property(install, "CLEANUP_MINUTES"));
    let problem = display_name_problem(&shown)
        .or_else(|| service_name_problem(&name))
        .or(cleanup.err());

    let error = match (problem, checked) {
        (Some(problem), _) | (None, Err(problem)) => problem,
        (None, Ok(port)) => {
            set_property(install, "DISPLAY_NAME", &shown);
            set_property(install, "SERVICE_NAME", &name);
            set_property(install, "WEB_PORT", &port.to_string());
            if let Ok(minutes) = cleanup {
                set_property(install, "CLEANUP_MINUTES", &minutes.to_string());
            }
            ""
        }
    };
    set_property(install, "NAMES_ERROR", error);
    ERROR_SUCCESS
}

/// Asks, while uninstalling, whether to delete the settings and files too, and
/// sets `REMOVE_DATA` if so. Without anyone to ask, everything is kept.
#[unsafe(no_mangle)]
pub extern "system" fn AskRemoveData(install: MSIHANDLE) -> u32 {
    // Already given on the command line.
    if !property(install, "REMOVE_DATA").is_empty() {
        return ERROR_SUCCESS;
    }
    let question = wide(
        "Also delete the print server's settings, log and any files waiting to be \
         printed?\n\nChoose No to keep them.",
    );
    // Windows Installer shows this itself, also when it is run from Settings.
    let style = MB_YESNO | MB_ICONQUESTION | MB_DEFBUTTON2;
    let answer = unsafe {
        let record = MsiCreateRecord(0);
        MsiRecordSetStringW(record, 0, question.as_ptr());
        let answer = MsiProcessMessage(install, INSTALLMESSAGE_USER + style as i32, record);
        MsiCloseHandle(record);
        answer
    };
    if answer == IDYES {
        set_property(install, "REMOVE_DATA", "1");
    }
    ERROR_SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_account_names() {
        let split = |typed| split_account(typed, "DESK");
        let local = Some((String::new(), "sam".to_string()));
        assert_eq!(split("sam"), local);
        assert_eq!(split(r".\sam"), local);
        assert_eq!(split(r"desk\sam"), local);
        assert_eq!(
            split(r"WORK\sam"),
            Some(("WORK".to_string(), "sam".to_string()))
        );
        for bad in ["", r".\", r"a\b\c"] {
            assert_eq!(split(bad), None, "accepted: {bad}");
        }
    }

    #[test]
    fn lists_printers() {
        // Every Windows PC this is built on has at least a virtual printer.
        let names = printers();
        println!("{names:?}");
        assert!(!names.is_empty());
    }

    /// Calls the two actions on the built package, without installing it:
    /// `cargo test -- --ignored` after build.ps1.
    #[test]
    #[ignore = "needs the built MSI"]
    fn actions_work_on_the_package() {
        use windows_sys::Win32::System::ApplicationInstallationAndServicing::{
            INSTALLUILEVEL_NONE, MsiOpenPackageW, MsiRecordGetStringW, MsiSetInternalUI,
            MsiViewFetch,
        };

        // Windows Installer does not accept a path with `..` in it.
        let dist = std::path::absolute(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../dist"),
        )
        .unwrap();
        // The newest package.
        let package = std::fs::read_dir(dist)
            .unwrap()
            .filter_map(|entry| Some(entry.ok()?.path()))
            .filter(|path| path.extension().is_some_and(|e| e == "msi"))
            .max()
            .expect("run build.ps1 first");
        let package = wide(&package.to_string_lossy());
        let mut session = 0;
        unsafe {
            MsiSetInternalUI(INSTALLUILEVEL_NONE, null_mut());
            assert_eq!(
                MsiOpenPackageW(package.as_ptr(), &mut session),
                ERROR_SUCCESS
            );
        }

        FillPrinters(session);
        let mut listed = Vec::new();
        unsafe {
            let database = MsiGetActiveDatabase(session);
            let mut view = 0;
            let query = wide("SELECT `Value` FROM `ComboBox`");
            assert_eq!(
                MsiDatabaseOpenViewW(database, query.as_ptr(), &mut view),
                ERROR_SUCCESS
            );
            MsiViewExecute(view, 0);
            let mut record = 0;
            while MsiViewFetch(view, &mut record) == ERROR_SUCCESS {
                let mut buffer = [0_u16; 256];
                let mut length = buffer.len() as u32;
                MsiRecordGetStringW(record, 1, buffer.as_mut_ptr(), &mut length);
                listed.push(String::from_utf16_lossy(&buffer[..length as usize]));
                MsiCloseHandle(record);
            }
            MsiCloseHandle(view);
            MsiCloseHandle(database);
        }
        let chosen = property(session, "PRINTER_NAME");
        println!("listed {listed:?}, chosen {chosen:?}");
        assert_eq!(listed.len(), printers().len());
        assert!(listed.contains(&chosen));

        let check = |user: &str, password: &str| {
            set_property(session, "SERVICE_USER", user);
            set_property(session, "SERVICE_PASSWORD", password);
            ValidateAccount(session);
            property(session, "ACCOUNT_ERROR")
        };
        assert_eq!(property(session, "SERVICE_NAME"), "PrintBridge");
        assert_eq!(property(session, "CLEANUP_MINUTES"), "1440");
        assert_eq!(property(session, "WEB_PORT"), "9080");
        set_property(session, "DISPLAY_NAME", " 办公室 Printer ");
        set_property(session, "SERVICE_NAME", " Office printer ");
        set_property(session, "WEB_PORT", "18080");
        ValidateNames(session);
        assert_eq!(property(session, "NAMES_ERROR"), "");
        assert_eq!(property(session, "SERVICE_NAME"), "Office printer");
        // Other scripts must come through the installer unchanged.
        assert_eq!(property(session, "DISPLAY_NAME"), "办公室 Printer");
        set_property(session, "WEB_PORT", "631");
        ValidateNames(session);
        assert!(property(session, "NAMES_ERROR").starts_with("Port 631"));

        assert_eq!(property(session, "ACCOUNT_KIND"), "builtin");
        assert_eq!(check("", ""), "");
        assert_eq!(
            property(session, "SERVICE_ACCOUNT"),
            r"NT AUTHORITY\LocalService"
        );

        set_property(session, "ACCOUNT_KIND", "user");
        assert!(check(r".\someone", "").starts_with("Enter the password"));
        assert!(check(r".\no-such-user-here", "wrong").starts_with("Windows did not"));
        assert!(check(r"a\b\c", "x").starts_with("Enter the account"));
        unsafe { MsiCloseHandle(session) };
    }

    #[test]
    fn checks_service_names() {
        assert_eq!(service_name_problem("PrintBridge"), None);
        assert_eq!(service_name_problem("Home printer 2"), None);
        for bad in ["", "a/b", "a\\b", "[x]", "a\"b", &"a".repeat(81)] {
            assert!(service_name_problem(bad).is_some(), "accepted: {bad}");
        }
        // The print spooler belongs to Windows.
        assert!(service_name_problem("Spooler").is_some());
    }

    #[test]
    fn checks_printer_names() {
        for good in ["", "Office Printer 2.0", "办公室打印机", &"a".repeat(63)] {
            assert_eq!(display_name_problem(good), None, "refused: {good}");
        }
        for bad in [
            "a\"b",
            r"a\b",
            "[x]",
            "a\nb",
            &"a".repeat(64),
            &"印".repeat(22),
        ] {
            assert!(display_name_problem(bad).is_some(), "accepted: {bad}");
        }
    }

    #[test]
    fn checks_cleanup_times() {
        assert_eq!(cleanup_minutes(" 1440 "), Ok(1440));
        assert_eq!(cleanup_minutes("1"), Ok(1));
        for bad in ["", "0", "-5", "1.5", "525601", "daily"] {
            assert!(cleanup_minutes(bad).is_err(), "accepted: {bad}");
        }
    }

    #[test]
    fn checks_web_ports() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let used = listener.local_addr().unwrap().port();
        assert!(web_port(&used.to_string(), None).is_err());
        // An installed copy's own port is fine.
        assert_eq!(web_port(&used.to_string(), Some(used)), Ok(used));
        drop(listener);
        assert_eq!(web_port(&format!(" {used} "), None), Ok(used));
        for bad in ["", "0", "65536", "80a", "631"] {
            assert!(web_port(bad, None).is_err(), "accepted: {bad}");
        }
    }

    #[test]
    fn a_wrong_password_is_refused() {
        assert!(!password_is_right("", "no-such-user-here", "wrong"));
    }
}
