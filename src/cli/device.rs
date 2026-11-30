//! `vrspi device`: turn browser access for this machine on and off.
//!
//! Contract: `.local/prd/vrspi-browser-connect.md`, "Spec v2". The command
//! only changes what is stored (`crate::device_access`); the Vrspi server
//! notices within a few seconds and runs or stops the tunnel itself
//! (`crate::remote::device_link`). Nothing here runs ssh, curl or any other
//! program.

use std::io;
use std::time::{Duration, Instant};

use crate::device_access::{self, RegisterError, Settings};

pub(crate) fn run_device_command(args: &[String]) -> io::Result<i32> {
    match args.first().map(String::as_str) {
        Some("connect") => connect(&args[1..]),
        Some("disconnect") => disconnect(),
        Some("status") | None => status(),
        Some("enroll") => {
            eprintln!(
                "`{0} device enroll` was replaced: browser access no longer needs SSH.\nRun `{0} device connect` instead.",
                crate::EXECUTABLE_NAME
            );
            Ok(1)
        }
        Some("-h" | "--help" | "help") => {
            print_usage();
            Ok(0)
        }
        Some(other) => {
            eprintln!("unknown device command: {other}");
            print_usage();
            Ok(2)
        }
    }
}

fn print_usage() {
    let name = crate::EXECUTABLE_NAME;
    eprintln!("{name} device: use this machine from a browser at app.vrspi.com");
    eprintln!();
    eprintln!(
        "  {name} device connect [--name NAME]   turn browser access on (signs in if needed)"
    );
    eprintln!("  {name} device status                  show whether this machine is reachable");
    eprintln!(
        "  {name} device disconnect              turn it off and remove this machine from the list"
    );
}

fn flag(args: &[String], name: &str) -> Option<String> {
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        if arg == name {
            return args.next().cloned();
        }
        if let Some(value) = arg.strip_prefix(&format!("{name}=")) {
            return Some(value.to_string());
        }
    }
    None
}

fn server_running() -> bool {
    crate::server::socket_paths::client_socket_path().exists()
}

fn connect(args: &[String]) -> io::Result<i32> {
    let mut settings = device_access::load_settings()?.unwrap_or_else(|| Settings {
        install_id: device_access::new_install_id(),
        ..Settings::default()
    });
    if settings.install_id.len() != 32 {
        settings.install_id = device_access::new_install_id();
    }
    settings.name = flag(args, "--name")
        .map(|name| device_access::sanitize_name(&name))
        .filter(|name| !name.is_empty())
        .or_else(|| Some(settings.name.clone()).filter(|name| !name.is_empty()))
        .unwrap_or_else(device_access::default_name);

    let mut settings = match device_access::register(settings) {
        Ok(settings) => settings,
        Err(RegisterError::Unreachable(message)) => {
            eprintln!(
                "could not reach {} ({message}). Check the connection and run this again.",
                device_access::relay_url()
            );
            return Ok(1);
        }
        Err(RegisterError::Refused(message)) => {
            eprintln!("error: {message}");
            return Ok(1);
        }
        Err(RegisterError::PlanRequired(message)) => {
            eprintln!("{message}");
            eprintln!("See plans: {}", crate::plan::PRICING_URL);
            return Ok(1);
        }
    };
    settings.browser_access = true;
    settings.session = crate::session::active_name();
    device_access::store_settings(&settings)?;

    println!(
        "Browser access is on for \"{}\". Open {} and pick it.",
        settings.name,
        device_access::relay_url()
            .replace("http://", "")
            .replace("https://", "")
    );
    if !server_running() {
        println!(
            "{0} is not running, so this machine is offline for now. Start `{1}` and it connects by itself.",
            crate::brand::PRODUCT_NAME,
            crate::EXECUTABLE_NAME
        );
        return Ok(0);
    }
    // The server re-reads the settings every few seconds; show the outcome.
    let deadline = Instant::now() + Duration::from_secs(15);
    let started_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0);
    while Instant::now() < deadline {
        if let Some(report) = device_access::read_status() {
            if report.at >= started_at && report.status != "connecting" && report.status != "off" {
                println!("{}", report.detail);
                return Ok(i32::from(report.status != "online"));
            }
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    println!(
        "Still connecting. Check later with `{} device status`.",
        crate::EXECUTABLE_NAME
    );
    Ok(0)
}

fn disconnect() -> io::Result<i32> {
    let Some(mut settings) = device_access::load_settings()? else {
        println!("Browser access was never turned on for this machine.");
        return Ok(0);
    };
    match device_access::revoke(&settings) {
        Ok(()) => {}
        Err(err) => eprintln!(
            "note: could not remove this machine on {} ({err}). Its key is deleted here anyway; you can also remove it from the device list there.",
            device_access::relay_url()
        ),
    }
    device_access::delete_token()?;
    settings.browser_access = false;
    settings.device_id = None;
    settings.tunnel_url = None;
    device_access::store_settings(&settings)?;
    println!("Browser access is off. This machine no longer appears at app.vrspi.com.");
    Ok(0)
}

fn status() -> io::Result<i32> {
    let settings = device_access::load_settings()?;
    let Some(settings) = settings.filter(|settings| settings.browser_access) else {
        println!(
            "Browser access is off. Turn it on with `{} device connect`.",
            crate::EXECUTABLE_NAME
        );
        return Ok(0);
    };
    println!("This machine: {}", settings.name);
    if let Some(relay) = &settings.relay_url {
        println!("Relay: {relay}");
    }
    if let Some(plan) = crate::plan::current_line() {
        println!("{plan}");
    }
    if settings.session != crate::session::active_name() {
        println!(
            "Runs in the Vrspi session \"{}\", not this one.",
            settings.session.as_deref().unwrap_or("default")
        );
    }
    if !server_running() {
        println!(
            "Offline: {} is not running. Start `{}` and it connects by itself.",
            crate::brand::PRODUCT_NAME,
            crate::EXECUTABLE_NAME
        );
        return Ok(1);
    }
    match device_access::read_status() {
        Some(report) => {
            println!("{}", report.detail);
            Ok(i32::from(report.status != "online"))
        }
        None => {
            println!("Starting…");
            Ok(1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|arg| arg.to_string()).collect()
    }

    #[test]
    fn the_name_flag_is_read_in_both_forms() {
        assert_eq!(
            flag(&args(&["--name", "studio"]), "--name").as_deref(),
            Some("studio")
        );
        assert_eq!(
            flag(&args(&["--name=studio"]), "--name").as_deref(),
            Some("studio")
        );
        assert_eq!(flag(&args(&["--other", "x"]), "--name"), None);
    }

    #[test]
    fn the_old_enroll_command_points_to_connect() {
        assert_eq!(
            run_device_command(&args(&["enroll", "--relay", "x"])).unwrap(),
            1
        );
    }

    #[test]
    fn an_unknown_command_is_a_usage_error() {
        assert_eq!(run_device_command(&args(&["frobnicate"])).unwrap(), 2);
    }
}
