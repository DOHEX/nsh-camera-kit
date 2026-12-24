use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use ndk_sys as sys;
use nsh::jni::JNIEnv;
use nsh::jni::errors::{Error as JniError, Result as JniResult};
use nsh::jni::objects::{GlobalRef, JValue};

use super::ndk::Owned;
use crate::backend::BackendSubscription;
use crate::types::CameraFacing;

type ContentListener = Arc<dyn Fn() + Send + Sync>;
type TextureListener = Arc<dyn Fn(u64) + Send + Sync>;

static NEXT_GENERATION: AtomicU64 = AtomicU64::new(1);
static NEXT_LISTENER: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PreviewContent {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) sensor_orientation: i32,
    pub(crate) facing: CameraFacing,
}

#[derive(Clone)]
pub(crate) struct PreviewTexture {
    pub(crate) texture: GlobalRef,
    pub(crate) generation: u64,
}

#[derive(Default)]
struct ViewSlot {
    texture: Option<PreviewTexture>,
    content: Option<PreviewContent>,
    on_content: Option<ContentListener>,
}

#[derive(Default)]
struct Registry {
    views: HashMap<u64, ViewSlot>,
    texture_listeners: Vec<(u64, TextureListener)>,
}

static REGISTRY: Mutex<Option<Registry>> = Mutex::new(None);

fn with_registry<R>(update: impl FnOnce(&mut Registry) -> R) -> R {
    let mut guard: MutexGuard<'_, Option<Registry>> = REGISTRY
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    update(guard.get_or_insert_with(Registry::default))
}

pub(crate) fn watch_view(view_id: u64, on_content: impl Fn() + Send + Sync + 'static) {
    with_registry(|registry| {
        registry.views.entry(view_id).or_default().on_content = Some(Arc::new(on_content));
    });
}

pub(crate) fn forget_view(view_id: u64) {
    with_registry(|registry| registry.views.remove(&view_id));
    notify_textures(view_id);
}

pub(crate) fn publish_texture(view_id: u64, texture: Option<GlobalRef>) {
    with_registry(|registry| {
        let slot = registry.views.entry(view_id).or_default();
        slot.texture = texture.map(|texture| PreviewTexture {
            texture,
            generation: NEXT_GENERATION.fetch_add(1, Ordering::Relaxed),
        });
    });
    notify_textures(view_id);
}

pub(crate) fn texture(view_id: u64) -> Option<PreviewTexture> {
    with_registry(|registry| {
        registry
            .views
            .get(&view_id)
            .and_then(|slot| slot.texture.clone())
    })
}

pub(crate) fn show(view_id: u64, content: PreviewContent) {
    let listener = with_registry(|registry| {
        let slot = registry.views.entry(view_id).or_default();
        if slot.content == Some(content) {
            return None;
        }
        slot.content = Some(content);
        slot.on_content.clone()
    });
    if let Some(listener) = listener {
        listener();
    }
}

pub(crate) fn content(view_id: u64) -> Option<PreviewContent> {
    with_registry(|registry| registry.views.get(&view_id).and_then(|slot| slot.content))
}

pub(crate) fn watch_textures(
    listener: impl Fn(u64) + Send + Sync + 'static,
) -> BackendSubscription {
    let id = NEXT_LISTENER.fetch_add(1, Ordering::Relaxed);
    with_registry(|registry| registry.texture_listeners.push((id, Arc::new(listener))));
    BackendSubscription::new(move || {
        with_registry(|registry| registry.texture_listeners.retain(|(entry, _)| *entry != id));
    })
}

fn notify_textures(view_id: u64) {
    let listeners: Vec<TextureListener> = with_registry(|registry| {
        registry
            .texture_listeners
            .iter()
            .map(|(_, listener)| listener.clone())
            .collect()
    });
    for listener in listeners {
        listener(view_id);
    }
}

pub(crate) struct PreviewSurface {
    window: Owned<sys::ANativeWindow>,
    surface: GlobalRef,
}

impl PreviewSurface {
    pub(crate) fn new(
        env: &mut JNIEnv<'_>,
        texture: &GlobalRef,
        width: u32,
        height: u32,
    ) -> JniResult<Self> {
        env.call_method(
            texture,
            "setDefaultBufferSize",
            "(II)V",
            &[JValue::Int(width as i32), JValue::Int(height as i32)],
        )?;
        let local = env.new_object(
            "android/view/Surface",
            "(Landroid/graphics/SurfaceTexture;)V",
            &[JValue::Object(texture.as_obj())],
        )?;
        let surface = env.new_global_ref(&local)?;
        // SAFETY: `env` is attached to this thread and `local` is a live local reference to an
        // `android.view.Surface`; the window it returns carries its own reference.
        let window =
            unsafe { sys::ANativeWindow_fromSurface(env.get_raw().cast(), local.as_raw().cast()) };
        // SAFETY: a window `ANativeWindow_fromSurface` acquired, released once by
        // `ANativeWindow_release`.
        let Some(window) = (unsafe { Owned::new(window, sys::ANativeWindow_release) }) else {
            release_surface(env, &surface);
            return Err(JniError::NullPtr("ANativeWindow_fromSurface"));
        };
        Ok(Self { window, surface })
    }

    pub(crate) fn window(&self) -> *mut sys::ANativeWindow {
        self.window.as_ptr()
    }
}

impl Drop for PreviewSurface {
    fn drop(&mut self) {
        let released = nsh::with_env(|env| {
            release_surface(env, &self.surface);
            Ok(())
        });
        if let Err(error) = released {
            log::warn!("nsh-camera-kit: the preview Surface was not released: {error}");
        }
    }
}

fn release_surface(env: &mut JNIEnv<'_>, surface: &GlobalRef) {
    if let Err(error) = env.call_method(surface, "release", "()V", &[]) {
        log::warn!("nsh-camera-kit: Surface.release failed: {error}");
    }
}
