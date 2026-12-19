//! Undoing a fresh install that failed part way.

/// The undo steps (real ones in `main.rs`; tests record them).
pub trait Undo {
    fn stop_service(&mut self) -> Result<(), String>;
    fn delete_service(&mut self) -> Result<(), String>;
    /// Undoes the SAS policy; reads its marker from the apps entry.
    fn remove_sas_policy(&mut self);
    fn remove_firewall(&mut self);
    fn remove_autostart(&mut self);
    fn remove_shortcuts(&mut self);
    fn unregister_uninstall(&mut self);
    fn remove_files(&mut self);
}

/// Undoes whatever a failed fresh install did. Every step is harmless when its
/// part was never done. If the service could not be removed, the apps entry and
/// the files stay, so the user can still uninstall from Settings → Apps.
/// Returns the problems (empty: fully undone).
pub fn roll_back(u: &mut impl Undo) -> Vec<String> {
    let mut problems = Vec::new();
    if let Err(e) = u.stop_service() {
        problems.push(e);
    }
    if let Err(e) = u.delete_service() {
        problems.push(e);
    }
    u.remove_sas_policy(); // before unregister_uninstall: its marker lives there
    u.remove_firewall();
    u.remove_autostart();
    u.remove_shortcuts();
    if problems.is_empty() {
        u.unregister_uninstall();
        u.remove_files();
    }
    problems
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Rec {
        log: Vec<&'static str>,
        delete_fails: bool,
    }

    impl Undo for Rec {
        fn stop_service(&mut self) -> Result<(), String> {
            self.log.push("stop");
            Ok(())
        }
        fn delete_service(&mut self) -> Result<(), String> {
            self.log.push("delete");
            if self.delete_fails {
                Err("denied".into())
            } else {
                Ok(())
            }
        }
        fn remove_sas_policy(&mut self) {
            self.log.push("sas");
        }
        fn remove_firewall(&mut self) {
            self.log.push("fw");
        }
        fn remove_autostart(&mut self) {
            self.log.push("run");
        }
        fn remove_shortcuts(&mut self) {
            self.log.push("lnk");
        }
        fn unregister_uninstall(&mut self) {
            self.log.push("entry");
        }
        fn remove_files(&mut self) {
            self.log.push("files");
        }
    }

    #[test]
    fn undoes_everything_in_order() {
        let mut r = Rec::default();
        assert!(roll_back(&mut r).is_empty());
        assert_eq!(r.log, ["stop", "delete", "sas", "fw", "run", "lnk", "entry", "files"]);
    }

    #[test]
    fn keeps_the_apps_entry_when_the_service_stays() {
        let mut r = Rec { delete_fails: true, ..Default::default() };
        assert_eq!(roll_back(&mut r), vec!["denied".to_string()]);
        assert_eq!(r.log, ["stop", "delete", "sas", "fw", "run", "lnk"]);
    }
}
