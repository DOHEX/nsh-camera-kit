use std::fmt;
use std::num::NonZeroU32;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Weak};

use super::SessionInner;
use crate::frame::{Frame, PixelFormatKind};

type FrameCallback = Box<dyn Fn(&Frame<'_>) + Send + Sync>;

/// Delivery hints for a Frame Consumer registered with
/// [`crate::CameraSession::on_frame_with`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub struct FrameConsumerOptions {
    /// Pixel layout this consumer asks the capture hardware to deliver.
    ///
    /// The earliest registered consumer with a preference decides the request; frames still
    /// arrive in whichever [`PixelFormatKind`] the backend delivers.
    pub pixel_format: Option<PixelFormatKind>,
    /// Lends this consumer every `decimation`-th frame the session lends, starting with the
    /// first.
    pub decimation: NonZeroU32,
}

impl Default for FrameConsumerOptions {
    fn default() -> Self {
        Self::new()
    }
}

impl FrameConsumerOptions {
    /// Creates options that lend every frame and state no pixel layout preference.
    pub const fn new() -> Self {
        Self {
            pixel_format: None,
            decimation: NonZeroU32::MIN,
        }
    }

    /// Asks the capture hardware to deliver frames in `pixel_format`.
    pub const fn with_pixel_format(mut self, pixel_format: PixelFormatKind) -> Self {
        self.pixel_format = Some(pixel_format);
        self
    }

    /// Lends this consumer every `decimation`-th frame the session lends.
    pub const fn with_decimation(mut self, decimation: NonZeroU32) -> Self {
        self.decimation = decimation;
        self
    }
}

pub(crate) struct FrameConsumer {
    id: u64,
    options: FrameConsumerOptions,
    offered: AtomicU64,
    active: AtomicBool,
    callback: FrameCallback,
}

impl FrameConsumer {
    pub(crate) fn offer(&self, frame: &Frame<'_>) {
        if !self.active.load(Ordering::Acquire) {
            return;
        }
        let index = self.offered.fetch_add(1, Ordering::Relaxed);
        if index.is_multiple_of(u64::from(self.options.decimation.get())) {
            (self.callback)(frame);
        }
    }
}

pub(crate) struct FrameConsumers {
    next_id: u64,
    entries: Arc<[Arc<FrameConsumer>]>,
}

impl FrameConsumers {
    pub(crate) fn new() -> Self {
        Self {
            next_id: 0,
            entries: Arc::new([]),
        }
    }

    pub(crate) fn add(
        &mut self,
        options: FrameConsumerOptions,
        callback: FrameCallback,
    ) -> Arc<FrameConsumer> {
        self.next_id = self.next_id.wrapping_add(1);
        let consumer = Arc::new(FrameConsumer {
            id: self.next_id,
            options,
            offered: AtomicU64::new(0),
            active: AtomicBool::new(true),
            callback,
        });
        self.entries = self
            .entries
            .iter()
            .cloned()
            .chain([consumer.clone()])
            .collect();
        consumer
    }

    pub(crate) fn remove(&mut self, id: u64) {
        self.entries = self
            .entries
            .iter()
            .filter(|consumer| consumer.id != id)
            .cloned()
            .collect();
    }

    pub(crate) fn snapshot(&self) -> Arc<[Arc<FrameConsumer>]> {
        self.entries.clone()
    }

    pub(crate) fn preferred_pixel_format(&self) -> Option<PixelFormatKind> {
        self.entries
            .iter()
            .find_map(|consumer| consumer.options.pixel_format)
    }
}

/// Registration of a Frame Consumer on a [`crate::CameraSession`].
///
/// Dropping this handle or calling [`FrameSubscription::unsubscribe`] stops lending frames to
/// the consumer. A lend already in progress on the capture thread can still invoke the consumer
/// once while the handle drops on another thread.
#[must_use = "dropping a FrameSubscription immediately unsubscribes the Frame Consumer"]
pub struct FrameSubscription {
    session: Weak<SessionInner>,
    consumer: Option<Arc<FrameConsumer>>,
}

impl FrameSubscription {
    pub(crate) fn new(session: Weak<SessionInner>, consumer: Arc<FrameConsumer>) -> Self {
        Self {
            session,
            consumer: Some(consumer),
        }
    }

    /// Stops lending frames to this Frame Consumer.
    pub fn unsubscribe(mut self) {
        self.cancel();
    }

    fn cancel(&mut self) {
        let Some(consumer) = self.consumer.take() else {
            return;
        };
        consumer.active.store(false, Ordering::Release);
        if let Some(session) = self.session.upgrade() {
            session.remove_frame_consumer(consumer.id);
        }
    }
}

impl Drop for FrameSubscription {
    fn drop(&mut self) {
        self.cancel();
    }
}

impl fmt::Debug for FrameSubscription {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FrameSubscription")
            .field("active", &self.consumer.is_some())
            .finish()
    }
}
