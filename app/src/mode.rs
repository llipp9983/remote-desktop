//! Who hosts this PC: the SYSTEM agent behind the control pipe ("서비스 모드"),
//! or this app itself (portable / development copy).
use control::PipeProbe;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostMode {
    /// The agent hosts; the UI shows its status and answers its approvals.
    Service,
    /// This process hosts, as before the service existed.
    Portable,
}

/// The pipe is up → `Service`. No pipe yet, but the service is installed or the
/// pipe name was overridden → still `Service` (wait for the agent rather than host
/// twice). Otherwise `Portable`.
pub fn choose_mode(probe: PipeProbe, service_installed: bool, dev_override: bool) -> HostMode {
    if probe == PipeProbe::Present || service_installed || dev_override {
        HostMode::Service
    } else {
        HostMode::Portable
    }
}

/// Whether the `RemoteDesktopHost` service is installed (SCM query, unelevated-safe).
pub fn service_installed() -> bool {
    control::service_installed(control::SERVICE_NAME)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pipe_present_means_service_mode() {
        assert!(matches!(
            choose_mode(PipeProbe::Present, false, false),
            HostMode::Service
        ));
    }

    #[test]
    fn installed_service_waits_for_agent_instead_of_hosting() {
        assert!(matches!(
            choose_mode(PipeProbe::Absent, true, false),
            HostMode::Service
        ));
    }

    #[test]
    fn dev_pipe_override_waits_for_agent() {
        assert!(matches!(
            choose_mode(PipeProbe::Absent, false, true),
            HostMode::Service
        ));
    }

    #[test]
    fn nothing_installed_is_portable() {
        assert!(matches!(
            choose_mode(PipeProbe::Absent, false, false),
            HostMode::Portable
        ));
    }
}
