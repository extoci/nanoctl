//! Ownership and recovery rules shared by Windows GPU encoding and its tests.

/// A timed-out encoder can retain its immediate-context lock. Capture and CPU
/// readback must never use that context, including on later frames.
pub(crate) fn isolated_gpu_device<T>(
    capture: &std::sync::Arc<T>,
    shareable: bool,
    create: impl FnOnce() -> anyhow::Result<std::sync::Arc<T>>,
) -> anyhow::Result<std::sync::Arc<T>> {
    anyhow::ensure!(
        shareable,
        "GPU encoder input requires a shared capture texture"
    );
    let encoder = create()?;
    anyhow::ensure!(
        !std::sync::Arc::ptr_eq(capture, &encoder),
        "GPU encoder requires an independent D3D11 device"
    );
    Ok(encoder)
}

pub(crate) struct SurfacePool<T> {
    surfaces: Vec<T>,
    capacity: usize,
}

impl<T: Clone> SurfacePool<T> {
    pub(crate) fn new(capacity: usize) -> Self {
        Self {
            surfaces: Vec::new(),
            capacity,
        }
    }

    /// Inspect ownership before cloning. A submitted sample, its buffer, or an
    /// encoder-held texture reference must prevent reuse, even after output arrives.
    pub(crate) fn acquire<E>(
        &mut self,
        is_unshared: impl Fn(&T) -> bool,
        create: impl FnOnce() -> Result<T, E>,
    ) -> Result<Option<T>, E> {
        if let Some(surface) = self.surfaces.iter().find(|surface| is_unshared(surface)) {
            return Ok(Some(surface.clone()));
        }
        if self.surfaces.len() == self.capacity {
            return Ok(None);
        }
        let surface = create()?;
        self.surfaces.push(surface.clone());
        Ok(Some(surface))
    }
}

pub(crate) struct DeviceRecovery<K> {
    lost_device: Option<K>,
}

impl<K> Default for DeviceRecovery<K> {
    fn default() -> Self {
        Self { lost_device: None }
    }
}

impl<K: PartialEq> DeviceRecovery<K> {
    pub(crate) fn record_loss(&mut self, device: K) {
        self.lost_device = Some(device);
    }

    /// Keep dropping cached frames until capture supplies a replacement device.
    pub(crate) fn accepts(&mut self, device: &K) -> bool {
        if self.lost_device.as_ref() == Some(device) {
            return false;
        }
        self.lost_device = None;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::convert::Infallible;
    use std::sync::Arc;

    fn acquire(pool: &mut SurfacePool<Arc<()>>) -> Option<Arc<()>> {
        pool.acquire::<Infallible>(
            |surface| Arc::strong_count(surface) == 1,
            || Ok(Arc::new(())),
        )
        .unwrap()
    }

    #[test]
    fn pool_growth_and_encoder_references_prevent_early_reuse() {
        let mut pool = SurfacePool::new(2);
        let sample = acquire(&mut pool).unwrap();
        let buffer = sample.clone();
        let texture = sample.clone();
        let second = acquire(&mut pool).unwrap();
        assert!(!Arc::ptr_eq(&sample, &second));
        assert!(acquire(&mut pool).is_none());
        drop(sample);
        assert!(acquire(&mut pool).is_none());
        drop(buffer);
        assert!(acquire(&mut pool).is_none());
        let first_address = Arc::as_ptr(&texture);
        drop(texture);
        let reused = acquire(&mut pool).unwrap();
        assert_eq!(Arc::as_ptr(&reused), first_address);
        assert!(!Arc::ptr_eq(&reused, &second));
    }

    #[test]
    fn recovery_drops_stale_frames_and_accepts_replacement_devices() {
        let mut recovery = DeviceRecovery::default();
        assert!(recovery.accepts(&1));
        recovery.record_loss(1);
        for _ in 0..10 {
            assert!(!recovery.accepts(&1));
        }
        assert!(recovery.accepts(&2));
        assert!(recovery.accepts(&2));
        recovery.record_loss(2);
        assert!(!recovery.accepts(&2));
        assert!(recovery.accepts(&3));
    }

    #[test]
    fn gpu_input_requires_shareable_pixels_and_an_independent_device() {
        let capture = Arc::new(());
        assert!(
            isolated_gpu_device(&capture, false, || panic!(
                "non-shareable input created a device"
            ))
            .is_err()
        );
        assert!(
            isolated_gpu_device(&capture, true, || anyhow::bail!("device creation failed"))
                .is_err()
        );
        assert!(isolated_gpu_device(&capture, true, || Ok(capture.clone())).is_err());
        let independent = Arc::new(());
        let chosen = isolated_gpu_device(&capture, true, || Ok(independent.clone())).unwrap();
        assert!(Arc::ptr_eq(&chosen, &independent));
    }
}
