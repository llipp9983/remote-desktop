//! The `RemoteDesktopHost` service: register, update, stop, start, delete.
use crate::paths::{service_command, SERVICE_DESCRIPTION, SERVICE_DISPLAY, SERVICE_NAME};
use std::ffi::OsString;
use std::path::Path;
use std::time::{Duration, Instant};
use windows_service::service::{
    Service, ServiceAccess, ServiceAction, ServiceActionType, ServiceErrorControl, ServiceFailureActions,
    ServiceFailureResetPeriod, ServiceInfo, ServiceStartType, ServiceState, ServiceType,
};
use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};

const LOCAL_SYSTEM: &str = "LocalSystem";

/// `ERROR_SERVICE_DOES_NOT_EXIST`
const NOT_FOUND: i32 = 1060;
/// `ERROR_SERVICE_NOT_ACTIVE`
const NOT_ACTIVE: i32 = 1062;
/// `ERROR_SERVICE_ALREADY_RUNNING`
const ALREADY_RUNNING: i32 = 1056;

fn manager(access: ServiceManagerAccess) -> Result<ServiceManager, String> {
    ServiceManager::local_computer(None::<&str>, access).map_err(|e| format!("서비스 관리자를 열 수 없습니다: {e}"))
}

fn os_error(e: &windows_service::Error) -> Option<i32> {
    match e {
        windows_service::Error::Winapi(io) => io.raw_os_error(),
        _ => None,
    }
}

/// Opens the service; `Ok(None)` if it is not registered.
fn open(access: ServiceAccess) -> Result<Option<Service>, String> {
    match manager(ServiceManagerAccess::CONNECT)?.open_service(SERVICE_NAME, access) {
        Ok(s) => Ok(Some(s)),
        Err(e) if os_error(&e) == Some(NOT_FOUND) => Ok(None),
        Err(e) => Err(format!("서비스를 열 수 없습니다: {e}")),
    }
}

pub fn exists() -> bool {
    matches!(open(ServiceAccess::QUERY_STATUS), Ok(Some(_)))
}

/// The registered command line (`"<dir>\remote.exe" --service`), if the service
/// exists: where an install from before `InstallLocation` was read back lives.
pub fn command() -> Option<String> {
    let service = open(ServiceAccess::QUERY_CONFIG).ok()??;
    let config = service.query_config().ok()?;
    Some(config.executable_path.to_string_lossy().into_owned())
}

fn info(exe: &Path) -> ServiceInfo {
    ServiceInfo {
        name: OsString::from(SERVICE_NAME),
        display_name: OsString::from(SERVICE_DISPLAY),
        service_type: ServiceType::OWN_PROCESS,
        start_type: ServiceStartType::AutoStart,
        error_control: ServiceErrorControl::Normal,
        executable_path: exe.to_path_buf(),
        launch_arguments: vec![OsString::from("--service")],
        dependencies: vec![],
        // Named explicitly (not None): ChangeServiceConfig treats None as "keep",
        // so an existing registration under another account is switched back.
        account_name: Some(OsString::from(LOCAL_SYSTEM)),
        account_password: Some(OsString::new()),
    }
}

/// Registers the service (or brings an existing registration up to date):
/// LocalSystem, automatic start, `"<exe>" --service`, restart after 5 s on the
/// first three failures, failure count reset after a day.
pub fn install_or_update(exe: &Path) -> Result<(), String> {
    let access = ServiceAccess::QUERY_STATUS
        | ServiceAccess::QUERY_CONFIG
        | ServiceAccess::CHANGE_CONFIG
        | ServiceAccess::START;
    let service = match open(access)? {
        Some(s) => {
            s.change_config(&info(exe)).map_err(|e| format!("서비스 설정을 바꿀 수 없습니다: {e}"))?;
            s
        }
        None => manager(ServiceManagerAccess::CONNECT | ServiceManagerAccess::CREATE_SERVICE)?
            .create_service(&info(exe), access)
            .map_err(|e| format!("서비스를 등록할 수 없습니다: {e}"))?,
    };
    service
        .set_description(SERVICE_DESCRIPTION)
        .map_err(|e| format!("서비스 설명을 쓸 수 없습니다: {e}"))?;
    let restart = ServiceAction { action_type: ServiceActionType::Restart, delay: Duration::from_secs(5) };
    service
        .update_failure_actions(ServiceFailureActions {
            reset_period: ServiceFailureResetPeriod::After(Duration::from_secs(24 * 60 * 60)),
            reboot_msg: None,
            command: None,
            actions: Some(vec![restart.clone(), restart.clone(), restart]),
        })
        .map_err(|e| format!("서비스 복구 동작을 설정할 수 없습니다: {e}"))?;
    // The SCM stores the command line exactly as given; check it is the one the
    // app expects (`"<exe>" --service`; quotes only matter with spaces).
    let config = service.query_config().map_err(|e| format!("서비스 설정을 읽을 수 없습니다: {e}"))?;
    let account = config.account_name.unwrap_or_default();
    if !account.to_string_lossy().eq_ignore_ascii_case(LOCAL_SYSTEM) {
        return Err(format!("서비스 계정이 LocalSystem이 아닙니다: {}", account.to_string_lossy()));
    }
    let stored = config.executable_path;
    let unquote = |s: &str| s.replace('"', "");
    if unquote(&stored.to_string_lossy()) != unquote(&service_command(exe)) {
        return Err(format!("서비스 실행 명령이 예상과 다릅니다: {}", stored.display()));
    }
    Ok(())
}

/// Stops the service and waits until it has stopped (the service ends its agent
/// with it). Not registered or not running: nothing to do.
pub fn stop(timeout: Duration) -> Result<(), String> {
    let Some(service) = open(ServiceAccess::QUERY_STATUS | ServiceAccess::STOP)? else {
        return Ok(());
    };
    match service.stop() {
        Ok(_) => {}
        Err(e) if os_error(&e) == Some(NOT_ACTIVE) => {}
        Err(e) => return Err(format!("서비스를 멈출 수 없습니다: {e}")),
    }
    let deadline = Instant::now() + timeout;
    loop {
        let state = service
            .query_status()
            .map_err(|e| format!("서비스 상태를 읽을 수 없습니다: {e}"))?
            .current_state;
        if state == ServiceState::Stopped {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(format!("서비스가 {}초 안에 멈추지 않았습니다.", timeout.as_secs()));
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

pub fn start() -> Result<(), String> {
    let service = open(ServiceAccess::START)?.ok_or_else(|| "서비스가 등록되어 있지 않습니다.".to_string())?;
    match service.start::<&str>(&[]) {
        Ok(()) => Ok(()),
        Err(e) if os_error(&e) == Some(ALREADY_RUNNING) => Ok(()),
        Err(e) => Err(format!("서비스를 시작할 수 없습니다: {e}")),
    }
}

/// Deletes the registration (the SCM removes it once the service has stopped).
pub fn delete() -> Result<(), String> {
    let Some(service) = open(ServiceAccess::DELETE)? else {
        return Ok(());
    };
    service.delete().map_err(|e| format!("서비스를 삭제할 수 없습니다: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registration_values() {
        let i = info(Path::new(r"C:\Program Files\Remote\remote.exe"));
        assert_eq!(i.name, "RemoteDesktopHost");
        assert_eq!(i.display_name, "ONVIA 호스트");
        assert_eq!(i.launch_arguments, vec![OsString::from("--service")]);
        assert_eq!(i.account_name, Some(OsString::from("LocalSystem")));
        assert_eq!(i.start_type, ServiceStartType::AutoStart);
        assert_eq!(i.service_type, ServiceType::OWN_PROCESS);
    }
}
