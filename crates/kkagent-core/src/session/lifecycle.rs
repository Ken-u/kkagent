//! Session lifecycle hooks — create / close vocabulary + slots.

use std::sync::Arc;
use tokio::sync::RwLock;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionCreateSource {
    Startup,
    Resume,
    Fork,
    /// In-memory subagent run: no session-store index entry, no disk session
    /// dir under `~/.kkagent/sessions` (scratch dir under the OS temp dir
    /// instead, cleaned up when the run finishes).
    Subagent,
    /// Embedded-SDK session: same disk footprint as [`Self::Subagent`] (a
    /// scratch dir under the OS temp dir, no session index entry), but it is
    /// the *top-level* agent rather than delegated work. Use it when another
    /// program embeds the agent loop and owns session persistence itself, so
    /// running it never writes to the user's real `~/.kkagent` session store.
    Ephemeral,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionCloseReason {
    Exit,
    Archive,
    /// The session record is being deleted or auto-discarded: its directory is
    /// already gone, so closing must not persist anything back into it
    /// (doing so resurrects an un-indexed ghost directory).
    Discard,
}

pub type LifecycleHook = Arc<dyn Fn(LifecycleEvent) + Send + Sync>;

#[derive(Debug, Clone)]
pub enum LifecycleEvent {
    Created { source: SessionCreateSource },
    WillClose { reason: SessionCloseReason },
}

#[derive(Default)]
pub struct SessionLifecycleHooks {
    hooks: RwLock<Vec<LifecycleHook>>,
}

impl SessionLifecycleHooks {
    pub fn new() -> Self {
        Self::default()
    }

    pub async fn register(&self, hook: LifecycleHook) {
        self.hooks.write().await.push(hook);
    }

    pub async fn fire_created(&self, source: SessionCreateSource) {
        let hooks = self.hooks.read().await.clone();
        let ev = LifecycleEvent::Created { source };
        for h in hooks {
            h(ev.clone());
        }
    }

    pub async fn fire_will_close(&self, reason: SessionCloseReason) {
        let hooks = self.hooks.read().await.clone();
        let ev = LifecycleEvent::WillClose { reason };
        for h in hooks {
            h(ev.clone());
        }
    }
}
