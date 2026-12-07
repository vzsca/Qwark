use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};

use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ResourceVector {
    pub cpu_millis: u64,
    pub memory_bytes: u64,
    pub storage_bytes: u64,
    pub pids: u64,
    pub gpu_memory_bytes: u64,
}

impl ResourceVector {
    fn checked_add(self, other: Self) -> Option<Self> {
        Some(Self {
            cpu_millis: self.cpu_millis.checked_add(other.cpu_millis)?,
            memory_bytes: self.memory_bytes.checked_add(other.memory_bytes)?,
            storage_bytes: self.storage_bytes.checked_add(other.storage_bytes)?,
            pids: self.pids.checked_add(other.pids)?,
            gpu_memory_bytes: self.gpu_memory_bytes.checked_add(other.gpu_memory_bytes)?,
        })
    }

    fn fits_within(self, capacity: Self) -> bool {
        self.cpu_millis <= capacity.cpu_millis
            && self.memory_bytes <= capacity.memory_bytes
            && self.storage_bytes <= capacity.storage_bytes
            && self.pids <= capacity.pids
            && self.gpu_memory_bytes <= capacity.gpu_memory_bytes
    }

    pub(crate) fn is_valid_request(self) -> bool {
        self.cpu_millis > 0
            && self.cpu_millis <= 1_000_000
            && self.memory_bytes > 0
            && self.memory_bytes <= (1_u64 << 50)
            && self.storage_bytes <= (1_u64 << 60)
            && self.pids > 0
            && self.pids <= 1_000_000
            && self.gpu_memory_bytes <= (1_u64 << 50)
    }

    fn saturating_sub(self, other: Self) -> Self {
        Self {
            cpu_millis: self.cpu_millis.saturating_sub(other.cpu_millis),
            memory_bytes: self.memory_bytes.saturating_sub(other.memory_bytes),
            storage_bytes: self.storage_bytes.saturating_sub(other.storage_bytes),
            pids: self.pids.saturating_sub(other.pids),
            gpu_memory_bytes: self.gpu_memory_bytes.saturating_sub(other.gpu_memory_bytes),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ResourceRequest {
    pub component_id: String,
    pub resources: ResourceVector,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ResourceLease {
    pub id: String,
    pub component_id: String,
    pub resources: ResourceVector,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ResourceSnapshot {
    pub capacity: ResourceVector,
    pub reserved: ResourceVector,
    pub available: ResourceVector,
    pub active_leases: usize,
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum ResourceError {
    #[error("resource capacity must provide non-zero CPU, memory, storage and PID budgets")]
    InvalidCapacity,
    #[error(
        "resource request must include a component ID and non-zero CPU, memory and PID values; storage and GPU memory are optional"
    )]
    InvalidRequest,
    #[error("requested resources exceed the configured capacity")]
    CapacityExceeded,
    #[error("resource accounting lock is poisoned")]
    LockPoisoned,
    #[error("resource accounting overflow")]
    AccountingOverflow,
}

#[derive(Default)]
struct ResourceState {
    next_id: u64,
    leases: BTreeMap<String, ResourceLease>,
}

struct ResourceInner {
    capacity: ResourceVector,
    state: Mutex<ResourceState>,
}

/// Thread-safe, in-memory resource reservation accounting.
///
/// Capacity is supplied by the caller. This manager does not inspect host
/// hardware, measure live usage, or enforce operating-system/container quotas.
#[derive(Clone)]
pub struct ResourceManager {
    inner: Arc<ResourceInner>,
}

impl ResourceManager {
    pub fn new(capacity: ResourceVector) -> Result<Self, ResourceError> {
        if capacity.cpu_millis == 0
            || capacity.cpu_millis > 1_000_000
            || capacity.memory_bytes == 0
            || capacity.memory_bytes > (1_u64 << 50)
            || capacity.storage_bytes == 0
            || capacity.storage_bytes > (1_u64 << 60)
            || capacity.pids == 0
            || capacity.pids > 1_000_000
            || capacity.gpu_memory_bytes > (1_u64 << 50)
        {
            return Err(ResourceError::InvalidCapacity);
        }
        Ok(Self {
            inner: Arc::new(ResourceInner {
                capacity,
                state: Mutex::new(ResourceState::default()),
            }),
        })
    }

    pub fn reserve(&self, request: ResourceRequest) -> Result<ResourceLease, ResourceError> {
        if request.component_id.trim().is_empty() || !request.resources.is_valid_request() {
            return Err(ResourceError::InvalidRequest);
        }

        let mut state = self
            .inner
            .state
            .lock()
            .map_err(|_| ResourceError::LockPoisoned)?;
        let reserved = Self::reserved_resources(&state)?;
        let next = reserved
            .checked_add(request.resources)
            .ok_or(ResourceError::AccountingOverflow)?;
        if !next.fits_within(self.inner.capacity) {
            return Err(ResourceError::CapacityExceeded);
        }

        state.next_id = state
            .next_id
            .checked_add(1)
            .ok_or(ResourceError::AccountingOverflow)?;
        let lease = ResourceLease {
            id: format!("lease-{}", state.next_id),
            component_id: request.component_id,
            resources: request.resources,
        };
        state.leases.insert(lease.id.clone(), lease.clone());
        Ok(lease)
    }

    /// Restore a reservation for a container that already exists.
    ///
    /// Unlike reserve, this deliberately permits the restored total to exceed
    /// current capacity: existing workloads cannot be made to disappear just
    /// because host capacity changed while Qwark was offline. The overcommit is
    /// still accounted for, so subsequent reserve calls remain blocked.
    pub fn restore(&self, request: ResourceRequest) -> Result<ResourceLease, ResourceError> {
        if request.component_id.trim().is_empty() || !request.resources.is_valid_request() {
            return Err(ResourceError::InvalidRequest);
        }

        let mut state = self
            .inner
            .state
            .lock()
            .map_err(|_| ResourceError::LockPoisoned)?;
        state.next_id = state
            .next_id
            .checked_add(1)
            .ok_or(ResourceError::AccountingOverflow)?;
        let lease = ResourceLease {
            id: format!("lease-{}", state.next_id),
            component_id: request.component_id,
            resources: request.resources,
        };
        state.leases.insert(lease.id.clone(), lease.clone());
        Ok(lease)
    }

    /// Releases one reservation. Returns false when the lease is unknown or
    /// has already been released.
    pub fn release(&self, lease_id: &str) -> Result<bool, ResourceError> {
        let mut state = self
            .inner
            .state
            .lock()
            .map_err(|_| ResourceError::LockPoisoned)?;
        Ok(state.leases.remove(lease_id).is_some())
    }

    /// Releases all reservations owned by a component and returns the count.
    pub fn release_component(&self, component_id: &str) -> Result<usize, ResourceError> {
        let mut state = self
            .inner
            .state
            .lock()
            .map_err(|_| ResourceError::LockPoisoned)?;
        let before = state.leases.len();
        state
            .leases
            .retain(|_, lease| lease.component_id != component_id);
        Ok(before - state.leases.len())
    }

    pub fn snapshot(&self) -> Result<ResourceSnapshot, ResourceError> {
        let state = self
            .inner
            .state
            .lock()
            .map_err(|_| ResourceError::LockPoisoned)?;
        let reserved = Self::reserved_resources(&state)?;
        Ok(ResourceSnapshot {
            capacity: self.inner.capacity,
            reserved,
            available: self.inner.capacity.saturating_sub(reserved),
            active_leases: state.leases.len(),
        })
    }

    pub fn leases(&self) -> Result<Vec<ResourceLease>, ResourceError> {
        let state = self
            .inner
            .state
            .lock()
            .map_err(|_| ResourceError::LockPoisoned)?;
        Ok(state.leases.values().cloned().collect())
    }

    fn reserved_resources(state: &ResourceState) -> Result<ResourceVector, ResourceError> {
        state
            .leases
            .values()
            .try_fold(ResourceVector::default(), |total, lease| {
                total
                    .checked_add(lease.resources)
                    .ok_or(ResourceError::AccountingOverflow)
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    fn capacity() -> ResourceVector {
        ResourceVector {
            cpu_millis: 4_000,
            memory_bytes: 8 * 1024,
            storage_bytes: 16 * 1024,
            pids: 256,
            gpu_memory_bytes: 2 * 1024,
        }
    }

    fn request(component_id: &str, cpu: u64, memory: u64) -> ResourceRequest {
        ResourceRequest {
            component_id: component_id.into(),
            resources: ResourceVector {
                cpu_millis: cpu,
                memory_bytes: memory,
                storage_bytes: 1024,
                pids: 32,
                gpu_memory_bytes: 0,
            },
        }
    }

    #[test]
    fn reservations_update_usage_and_release_cleanly() {
        let manager = ResourceManager::new(capacity()).unwrap();
        let lease = manager.reserve(request("model-a", 1_500, 2_048)).unwrap();
        let snapshot = manager.snapshot().unwrap();
        assert_eq!(snapshot.reserved.cpu_millis, 1_500);
        assert_eq!(snapshot.reserved.memory_bytes, 2_048);
        assert_eq!(snapshot.active_leases, 1);

        assert!(manager.release(&lease.id).unwrap());
        assert!(!manager.release(&lease.id).unwrap());
        assert_eq!(
            manager.snapshot().unwrap().reserved,
            ResourceVector::default()
        );
    }

    #[test]
    fn rejects_overcommit_without_mutating_accounting() {
        let manager = ResourceManager::new(capacity()).unwrap();
        manager.reserve(request("model-a", 3_000, 4_096)).unwrap();
        assert_eq!(
            manager.reserve(request("model-b", 1_500, 1_024)),
            Err(ResourceError::CapacityExceeded)
        );
        assert_eq!(manager.snapshot().unwrap().active_leases, 1);
    }

    #[test]
    fn restores_existing_overcommitted_workloads_without_blocking_startup() {
        let manager = ResourceManager::new(capacity()).unwrap();
        let lease = manager
            .restore(request("existing-container", 5_000, 10_000))
            .unwrap();
        let snapshot = manager.snapshot().unwrap();
        assert_eq!(snapshot.active_leases, 1);
        assert_eq!(snapshot.reserved.cpu_millis, 5_000);
        assert_eq!(snapshot.available.cpu_millis, 0);
        assert_eq!(
            manager.reserve(request("new-container", 1, 1)),
            Err(ResourceError::CapacityExceeded)
        );
        assert!(manager.release(&lease.id).unwrap());
    }

    #[test]
    fn component_release_clears_all_its_leases_only() {
        let manager = ResourceManager::new(capacity()).unwrap();
        manager.reserve(request("tool-a", 500, 512)).unwrap();
        manager.reserve(request("tool-a", 500, 512)).unwrap();
        manager.reserve(request("tool-b", 500, 512)).unwrap();
        assert_eq!(manager.release_component("tool-a").unwrap(), 2);
        let leases = manager.leases().unwrap();
        assert_eq!(leases.len(), 1);
        assert_eq!(leases[0].component_id, "tool-b");
    }

    #[test]
    fn gpu_memory_is_accounted_and_capacity_is_enforced() {
        let manager = ResourceManager::new(capacity()).unwrap();
        let mut gpu_request = request("model-gpu", 1_000, 1_024);
        gpu_request.resources.gpu_memory_bytes = 1_500;
        manager.reserve(gpu_request.clone()).unwrap();
        gpu_request.component_id = "second-model".into();
        assert_eq!(
            manager.reserve(gpu_request),
            Err(ResourceError::CapacityExceeded)
        );
    }

    #[test]
    fn reservations_are_atomic_across_threads() {
        let manager = ResourceManager::new(capacity()).unwrap();
        let handles: Vec<_> = (0..8)
            .map(|index| {
                let manager = manager.clone();
                thread::spawn(move || {
                    manager
                        .reserve(request(&format!("worker-{index}"), 1_000, 1_024))
                        .is_ok()
                })
            })
            .collect();
        let successes = handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .filter(|success| *success)
            .count();
        assert_eq!(successes, 4);
        assert_eq!(manager.snapshot().unwrap().reserved.cpu_millis, 4_000);
    }

    #[test]
    fn rejects_invalid_capacity_and_requests() {
        assert_eq!(
            ResourceManager::new(ResourceVector::default()).err(),
            Some(ResourceError::InvalidCapacity)
        );
        let manager = ResourceManager::new(capacity()).unwrap();
        assert_eq!(
            manager.reserve(request(" ", 1, 1)),
            Err(ResourceError::InvalidRequest)
        );
        assert_eq!(
            manager.reserve(request("valid", 0, 1)),
            Err(ResourceError::InvalidRequest)
        );
    }
}
