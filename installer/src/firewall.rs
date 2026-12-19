//! The Windows Firewall rule that lets ONVIA's connections in. A phone on
//! LTE/5G (behind its carrier's NAT) can only dial out, so it reaches a PC
//! only if the PC accepts that first packet: hole punching alone does not
//! open the firewall for an address the PC has not sent to. The rule covers
//! remote.exe and UDP only; every connection still has to pass ONVIA's own
//! pinned-key handshake.
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::Command;

const RULE: &str = "ONVIA";
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// `netsh` arguments adding the rule for `exe`.
pub fn add_args(exe: &Path) -> Vec<String> {
    [
        "advfirewall", "firewall", "add", "rule", &format!("name={RULE}"), "dir=in", "action=allow",
        &format!("program={}", exe.display()), "protocol=UDP", "profile=any", "enable=yes",
    ]
    .map(String::from)
    .to_vec()
}

/// `netsh` arguments deleting every rule named ONVIA.
pub fn delete_args() -> Vec<String> {
    ["advfirewall", "firewall", "delete", "rule", &format!("name={RULE}")].map(String::from).to_vec()
}

fn netsh(args: &[String]) -> Result<(), String> {
    let out = Command::new("netsh")
        .args(args)
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| e.to_string())?;
    match out.status.success() {
        true => Ok(()),
        false => Err(String::from_utf8_lossy(&out.stdout).trim().to_string()),
    }
}

/// Puts the rule for `exe` in place (an older one, maybe for another folder,
/// goes first). Needs an elevated process.
pub fn allow(exe: &Path) -> Result<(), String> {
    remove();
    netsh(&add_args(exe))
}

/// Deletes the rule (nothing if there is none).
pub fn remove() {
    let _ = netsh(&delete_args());
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn rule_allows_only_remote_exe_over_udp_inbound() {
        let a = add_args(Path::new(r"C:\Program Files\ONVIA\remote.exe"));
        assert_eq!(
            a,
            [
                "advfirewall", "firewall", "add", "rule", "name=ONVIA", "dir=in", "action=allow",
                r"program=C:\Program Files\ONVIA\remote.exe", "protocol=UDP", "profile=any", "enable=yes",
            ]
        );
        assert_eq!(delete_args(), ["advfirewall", "firewall", "delete", "rule", "name=ONVIA"]);
    }
}
