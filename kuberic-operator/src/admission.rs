use anyhow::{ensure, Result};
use tokio::sync::Mutex;

use crate::{Allocation, NativeOwner};

/// Backend-local admission retained across controller-facade recreation.
/// Reserve only for fresh, unprovisioned resources, never to import API status.
#[derive(Default)]
pub struct BackendAdmission {
    allocation: Mutex<Option<Allocation>>,
    effect_scopes: Mutex<std::collections::BTreeMap<String, NativeOwner>>,
}

impl BackendAdmission {
    /// Pin observation rights across facade recreation, not recovery or native authority.
    pub async fn owner_scope(
        &self,
        uid: &str,
        observed: Option<&NativeOwner>,
    ) -> Option<NativeOwner> {
        let mut scopes = self.effect_scopes.lock().await;
        if let Some(owner) = observed {
            scopes.entry(uid.into()).or_insert_with(|| owner.clone());
        }
        scopes.get(uid).cloned()
    }

    pub async fn reserve(&self, allocation: &Allocation) -> Result<()> {
        let mut original = self.allocation.lock().await;
        if let Some(original) = original.as_ref() {
            ensure!(
                original == allocation,
                "backend already admitted a different allocation"
            );
        } else {
            *original = Some(allocation.clone());
        }
        Ok(())
    }

    pub async fn allocation(&self) -> Option<Allocation> {
        self.allocation.lock().await.clone()
    }

    pub async fn require(&self, allocation: &Allocation) -> Result<()> {
        ensure!(
            self.allocation
                .lock()
                .await
                .as_ref()
                .is_some_and(|reserved| allocation.matches_reservation(reserved)),
            "backend has no original allocation admission; status cannot reconstruct it"
        );
        Ok(())
    }
}
