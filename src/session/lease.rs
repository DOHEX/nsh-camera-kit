use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use crate::backend::BackendId;
use crate::error::{CameraError, CameraErrorKind};

static NEXT_LEASE_TOKEN: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct DeviceLeaseKey {
    backend_id: BackendId,
    device_id: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LeaseOwner {
    session_id: u64,
    token: u64,
}

static DEVICE_LEASES: OnceLock<Mutex<HashMap<DeviceLeaseKey, LeaseOwner>>> = OnceLock::new();

fn device_leases() -> &'static Mutex<HashMap<DeviceLeaseKey, LeaseOwner>> {
    DEVICE_LEASES.get_or_init(|| Mutex::new(HashMap::new()))
}

pub(crate) struct DeviceLease {
    key: DeviceLeaseKey,
    token: u64,
}

impl DeviceLease {
    pub(crate) fn acquire(
        backend_id: BackendId,
        device_id: &str,
        session_id: u64,
    ) -> Result<Self, CameraError> {
        let mut map = device_leases()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let key = DeviceLeaseKey {
            backend_id,
            device_id: device_id.to_owned(),
        };
        if let Some(owner) = map.get(&key)
            && owner.session_id != session_id
        {
            return Err(CameraError::new(
                CameraErrorKind::Busy,
                format!("camera device `{device_id}` is already in use by another session"),
            ));
        }
        let token = NEXT_LEASE_TOKEN.fetch_add(1, Ordering::Relaxed);
        map.insert(key.clone(), LeaseOwner { session_id, token });
        Ok(Self { key, token })
    }
}

impl Drop for DeviceLease {
    fn drop(&mut self) {
        let mut map = device_leases()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(owner) = map.get(&self.key)
            && owner.token == self.token
        {
            map.remove(&self.key);
        }
    }
}
