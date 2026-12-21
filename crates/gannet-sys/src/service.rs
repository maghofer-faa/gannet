//! Running gannet-agent as a Windows service: install, remove, start and
//! stop it through the service control manager (SCM), run under the SCM,
//! write to the Event Log, and point stderr at a log file.
//!
//! Built on the `windows-service` crate; its dispatcher macro uses `unsafe`,
//! which is why this lives here and not in the agent.

use std::ffi::OsString;
use std::io;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use windows_service::service::{
    ServiceAccess, ServiceControl, ServiceControlAccept, ServiceErrorControl, ServiceExitCode,
    ServiceInfo, ServiceStartType, ServiceState, ServiceStatus, ServiceType,
};
use windows_service::service_control_handler::{self, ServiceControlHandlerResult};
use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};
use windows_service::{define_windows_service, service_dispatcher};
use windows_sys::Win32::Foundation::HANDLE;

/// The account a service runs as.
#[derive(Clone, PartialEq, Eq)]
pub enum Account {
    /// The built-in SYSTEM account.
    LocalSystem,
    /// A user account (`.\name` for a local one, `DOMAIN\name`), with its
    /// password, which Windows keeps for the SCM.
    User {
        /// Account name.
        name: String,
        /// Its password.
        password: String,
    },
}

impl std::fmt::Debug for Account {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::LocalSystem => f.write_str("LocalSystem"),
            // Never the password.
            Self::User { name, .. } => write!(f, "User({name})"),
        }
    }
}

/// A service to install.
#[derive(Debug, Clone)]
pub struct ServiceSpec {
    /// Service name (also the Event Log source).
    pub name: String,
    /// Name shown in the Services console.
    pub display_name: String,
    /// One line for the Services console.
    pub description: String,
    /// The program the SCM starts.
    pub exe: PathBuf,
    /// Its arguments.
    pub args: Vec<OsString>,
    /// Who it runs as.
    pub account: Account,
}

fn err(e: windows_service::Error) -> io::Error {
    match e {
        windows_service::Error::Winapi(io) => io,
        other => io::Error::other(other.to_string()),
    }
}

fn manager(create: bool) -> io::Result<ServiceManager> {
    let access = if create {
        ServiceManagerAccess::CONNECT | ServiceManagerAccess::CREATE_SERVICE
    } else {
        ServiceManagerAccess::CONNECT
    };
    ServiceManager::local_computer(None::<&str>, access).map_err(err)
}

/// Install `spec`: started automatically with Windows (delayed, so the
/// network is up), restarted by the SCM if it crashes, registered as an
/// Event Log source. A user account is granted the right to log on as a
/// service. Needs an administrator.
pub fn install(spec: &ServiceSpec) -> io::Result<()> {
    let (account_name, account_password) = match &spec.account {
        Account::LocalSystem => (None, None),
        Account::User { name, password } => {
            let name = if name.contains('\\') || name.contains('@') {
                name.clone()
            } else {
                format!(".\\{name}")
            };
            crate::lsa::grant_service_logon(&name)?;
            (Some(OsString::from(name)), Some(OsString::from(password)))
        }
    };
    let info = ServiceInfo {
        name: spec.name.clone().into(),
        display_name: spec.display_name.clone().into(),
        service_type: ServiceType::OWN_PROCESS,
        start_type: ServiceStartType::AutoStart,
        error_control: ServiceErrorControl::Normal,
        executable_path: spec.exe.clone(),
        launch_arguments: spec.args.clone(),
        dependencies: Vec::new(),
        account_name,
        account_password,
    };
    let service = manager(true)?
        .create_service(&info, ServiceAccess::CHANGE_CONFIG | ServiceAccess::START)
        .map_err(err)?;
    service.set_description(&spec.description).map_err(err)?;
    let _ = service.set_delayed_auto_start(true);
    // Restart after a crash: 10 s, 30 s, then every 60 s.
    let actions = windows_service::service::ServiceFailureActions {
        reset_period: windows_service::service::ServiceFailureResetPeriod::After(
            Duration::from_secs(24 * 3600),
        ),
        reboot_msg: None,
        command: None,
        actions: Some(
            [10, 30, 60]
                .into_iter()
                .map(|s| windows_service::service::ServiceAction {
                    action_type: windows_service::service::ServiceActionType::Restart,
                    delay: Duration::from_secs(s),
                })
                .collect(),
        ),
    };
    let _ = service.update_failure_actions(actions);
    register_event_source(&spec.name)
}

/// Stop (waiting up to `wait`) and remove service `name`, and its Event Log
/// source. Needs an administrator.
pub fn uninstall(name: &str, wait: Duration) -> io::Result<()> {
    let service = manager(false)?
        .open_service(
            name,
            ServiceAccess::QUERY_STATUS | ServiceAccess::STOP | ServiceAccess::DELETE,
        )
        .map_err(err)?;
    if service.query_status().map_err(err)?.current_state != ServiceState::Stopped {
        let _ = service.stop();
        wait_for(&service, ServiceState::Stopped, wait)?;
    }
    service.delete().map_err(err)?;
    let _ = std::process::Command::new("reg")
        .args(["delete", &event_source_key(name), "/f"])
        .output();
    Ok(())
}

/// Start service `name` and wait (up to `wait`) until it runs.
pub fn start(name: &str, wait: Duration) -> io::Result<()> {
    let service = manager(false)?
        .open_service(name, ServiceAccess::QUERY_STATUS | ServiceAccess::START)
        .map_err(err)?;
    service.start::<&str>(&[]).map_err(err)?;
    wait_for(&service, ServiceState::Running, wait)
}

/// Stop service `name` and wait (up to `wait`) until it has stopped.
pub fn stop(name: &str, wait: Duration) -> io::Result<()> {
    let service = manager(false)?
        .open_service(name, ServiceAccess::QUERY_STATUS | ServiceAccess::STOP)
        .map_err(err)?;
    if service.query_status().map_err(err)?.current_state != ServiceState::Stopped {
        service.stop().map_err(err)?;
    }
    wait_for(&service, ServiceState::Stopped, wait)
}

/// The state of service `name` (`None`: not installed), as a word.
pub fn state(name: &str) -> io::Result<Option<&'static str>> {
    let service = match manager(false)?.open_service(name, ServiceAccess::QUERY_STATUS) {
        Ok(s) => s,
        Err(windows_service::Error::Winapi(e)) if e.raw_os_error() == Some(1060) => {
            return Ok(None);
        }
        Err(e) => return Err(err(e)),
    };
    Ok(Some(
        match service.query_status().map_err(err)?.current_state {
            ServiceState::Stopped => "stopped",
            ServiceState::StartPending => "starting",
            ServiceState::StopPending => "stopping",
            ServiceState::Running => "running",
            ServiceState::ContinuePending | ServiceState::PausePending => "changing",
            ServiceState::Paused => "paused",
        },
    ))
}

fn wait_for(
    service: &windows_service::service::Service,
    want: ServiceState,
    wait: Duration,
) -> io::Result<()> {
    let deadline = Instant::now() + wait;
    loop {
        let status = service.query_status().map_err(err)?;
        if status.current_state == want {
            return Ok(());
        }
        if want == ServiceState::Running && status.current_state == ServiceState::Stopped {
            return Err(io::Error::other(format!(
                "the service stopped while starting (exit code {:?}); see the Event Log and \
                 the log files in its state folder",
                status.exit_code
            )));
        }
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("the service is still {:?}", status.current_state),
            ));
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

// ------------------------------------------------------------ under the SCM

/// What the service does: runs until the receiver gets a message (the SCM
/// asked it to stop), then returns the process exit code (0 for success).
pub type ServiceMain = Box<dyn Fn(mpsc::Receiver<()>) -> u32 + Send + Sync>;

static SERVICE: OnceLock<(String, ServiceMain)> = OnceLock::new();

/// How long a stop may take before the SCM gives up on it.
const STOP_HINT: Duration = Duration::from_secs(60);

define_windows_service!(ffi_service_main, service_main);

/// Hand this process to the SCM as service `name`, running `main`. Blocks
/// until the service stops. Fails at once if the process was not started
/// by the SCM.
pub fn run(name: &str, main: ServiceMain) -> io::Result<()> {
    if SERVICE.set((name.to_owned(), main)).is_err() {
        return Err(io::Error::other("the service is already running"));
    }
    service_dispatcher::start(name, ffi_service_main).map_err(err)
}

fn service_main(_args: Vec<OsString>) {
    let Some((name, main)) = SERVICE.get() else {
        return;
    };
    let (stop_tx, stop_rx) = mpsc::channel();
    let handler = move |control| match control {
        ServiceControl::Stop | ServiceControl::Shutdown => {
            let _ = stop_tx.send(());
            ServiceControlHandlerResult::NoError
        }
        ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
        _ => ServiceControlHandlerResult::NotImplemented,
    };
    let Ok(status) = service_control_handler::register(name, handler) else {
        return;
    };
    let set = |state, accept, exit: u32, hint: Duration| {
        let _ = status.set_service_status(ServiceStatus {
            service_type: ServiceType::OWN_PROCESS,
            current_state: state,
            controls_accepted: accept,
            exit_code: ServiceExitCode::Win32(exit),
            checkpoint: 0,
            wait_hint: hint,
            process_id: None,
        });
    };
    set(
        ServiceState::Running,
        ServiceControlAccept::STOP | ServiceControlAccept::SHUTDOWN,
        0,
        Duration::ZERO,
    );
    // `main` sees the stop request; tell the SCM a stop is under way first.
    let (fwd_tx, fwd_rx) = mpsc::channel();
    std::thread::scope(|s| {
        s.spawn(move || {
            if stop_rx.recv().is_ok() {
                set(
                    ServiceState::StopPending,
                    ServiceControlAccept::empty(),
                    0,
                    STOP_HINT,
                );
                let _ = fwd_tx.send(());
            }
        });
        let code = main(fwd_rx);
        set(
            ServiceState::Stopped,
            ServiceControlAccept::empty(),
            code,
            Duration::ZERO,
        );
    });
}

// ---------------------------------------------------------------- Event Log

fn event_source_key(name: &str) -> String {
    format!(r"HKLM\SYSTEM\CurrentControlSet\Services\EventLog\Application\{name}")
}

/// Register `name` as an Event Log source. EventCreate.exe's messages are
/// plain "%1", so the Event Viewer shows the text as written.
fn register_event_source(name: &str) -> io::Result<()> {
    let key = event_source_key(name);
    let file = r"%SystemRoot%\System32\EventCreate.exe";
    for args in [
        vec![
            "add",
            &key,
            "/v",
            "EventMessageFile",
            "/t",
            "REG_EXPAND_SZ",
            "/d",
            file,
            "/f",
        ],
        vec![
            "add",
            &key,
            "/v",
            "TypesSupported",
            "/t",
            "REG_DWORD",
            "/d",
            "7",
            "/f",
        ],
    ] {
        let out = std::process::Command::new("reg").args(&args).output()?;
        if !out.status.success() {
            return Err(io::Error::other(format!(
                "cannot register the Event Log source: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
    }
    Ok(())
}

/// Write `text` to the Application Event Log as an error from `source`.
/// Best effort: a missing source or a full log is ignored.
pub fn report_error(source: &str, text: &str) {
    use windows_sys::Win32::System::EventLog::{
        DeregisterEventSource, EVENTLOG_ERROR_TYPE, RegisterEventSourceW, ReportEventW,
    };
    let source = wide(source);
    let text = wide(text);
    // SAFETY: both strings are NUL-terminated and outlive the calls; the
    // handle is checked and released.
    unsafe {
        let h = RegisterEventSourceW(std::ptr::null(), source.as_ptr());
        if h.is_null() {
            return;
        }
        let strings = [text.as_ptr()];
        // Event 1 of EventCreate.exe is "%1".
        ReportEventW(
            h,
            EVENTLOG_ERROR_TYPE,
            0,
            1,
            std::ptr::null_mut(),
            1,
            0,
            strings.as_ptr(),
            std::ptr::null(),
        );
        DeregisterEventSource(h);
    }
}

// ------------------------------------------------------------------ stderr

/// Make `file` this process's stderr and stdout, so everything the agent
/// prints goes to its log file (a service has no console). The previous
/// handles are not closed.
pub fn redirect_output(file: &std::fs::File) -> io::Result<()> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::Console::{STD_ERROR_HANDLE, STD_OUTPUT_HANDLE, SetStdHandle};
    // Leak a duplicate so the handle stays valid however long std uses it.
    let keep = file.try_clone()?;
    let h = keep.as_raw_handle() as HANDLE;
    std::mem::forget(keep);
    for which in [STD_ERROR_HANDLE, STD_OUTPUT_HANDLE] {
        // SAFETY: `h` is an open file handle that is never closed.
        if unsafe { SetStdHandle(which, h) } == 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}
