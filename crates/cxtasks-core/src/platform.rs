//! Host facts via a `OnceLock`, like [`crate::notify`].
//! Everything here is a QUESTION, never a capability: nothing may decide whether a run happens
//! (invariant 19).

use std::sync::OnceLock;

type Probe = Box<dyn Fn() -> bool + Send + Sync>;

static DRAIN_INSTALLED: OnceLock<Probe> = OnceLock::new();

/// Teaches this process whether a drain loop is installed (a launchd query in
/// `cxtasks_lib::launchd`). Installed by every binary that can be asked.
pub fn set_drain_probe(probe: Probe) -> bool {
    let installed = DRAIN_INSTALLED.set(probe).is_ok();
    if !installed {
        log::warn!("a drain probe was already installed; keeping the first one");
    }
    installed
}

/// Is something going to drain the background queue on this host?
///  *Defaults to `true` with no probe, deliberately**: an unprobed process can't know, and a false
/// *"runner isn't running" warning (gotcha #18) trains you to dismiss the real one.
pub fn drain_is_installed() -> bool {
    DRAIN_INSTALLED.get().map(|p| p()).unwrap_or(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Unprobed must not warn. See the note on `drain_is_installed`: the
    /// failure this prevents is a permanent false alarm on every queue.
    #[test]
    fn an_unprobed_host_stays_quiet_rather_than_crying_wolf() {
        // Runs before any probe is installed in this binary; no test here
        // installs one, so this is deterministic.
        assert!(drain_is_installed());
    }
}
