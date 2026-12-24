use std::collections::BTreeSet;
use std::ffi::{CStr, c_char, c_void};
use std::ptr;
use std::sync::{Mutex, MutexGuard, OnceLock};

use ndk_sys as sys;
use nsh::jni::JNIEnv;
use nsh::jni::errors::Result as JniResult;
use nsh::jni::objects::{GlobalRef, JObject, JValue};
use nsh_core::ROOT_ID;

use crate::PreviewSample;

const SAMPLE_EDGE: i32 = 32;
const FNV_OFFSET: u32 = 0x811c_9dc5;
const FNV_PRIME: u32 = 0x0100_0193;

static OPEN: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());

struct Watcher {
    _manager: *mut sys::ACameraManager,
}

// SAFETY: the manager is created once, never freed, and only read by the NDK's own threads.
unsafe impl Send for Watcher {}
// SAFETY: as above.
unsafe impl Sync for Watcher {}

fn open_set() -> MutexGuard<'static, BTreeSet<String>> {
    OPEN.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn camera_id(id: *const c_char) -> Option<String> {
    if id.is_null() {
        return None;
    }
    // SAFETY: the NDK passes a NUL-terminated camera id that lives for the callback.
    Some(unsafe { CStr::from_ptr(id) }.to_string_lossy().into_owned())
}

unsafe extern "C" fn camera_available(_context: *mut c_void, id: *const c_char) {
    if let Some(id) = camera_id(id) {
        open_set().remove(&id);
    }
}

unsafe extern "C" fn camera_unavailable(_context: *mut c_void, id: *const c_char) {
    if let Some(id) = camera_id(id) {
        open_set().insert(id);
    }
}

fn watch_availability() {
    static WATCHER: OnceLock<Watcher> = OnceLock::new();
    WATCHER.get_or_init(|| {
        // SAFETY: `ACameraManager_create` returns a manager this probe keeps for the process.
        let manager = unsafe { sys::ACameraManager_create() };
        let callbacks = Box::leak(Box::new(sys::ACameraManager_AvailabilityCallbacks {
            context: ptr::null_mut(),
            onCameraAvailable: Some(camera_available),
            onCameraUnavailable: Some(camera_unavailable),
        }));
        if !manager.is_null() {
            // SAFETY: the manager and the leaked callbacks live for the process.
            unsafe { sys::ACameraManager_registerAvailabilityCallback(manager, callbacks) };
        }
        Watcher { _manager: manager }
    });
}

pub(crate) fn open_camera_ids() -> Vec<String> {
    watch_availability();
    open_set().iter().cloned().collect()
}

pub(crate) fn sample_previews() -> Vec<PreviewSample> {
    nsh::with_env(|env| {
        let Some(root) = nsh::native_view(env, ROOT_ID)? else {
            return Ok(Vec::new());
        };
        let mut views = Vec::new();
        collect_texture_views(env, root.as_obj(), &mut views)?;
        views.iter().map(|view| sample(env, view)).collect()
    })
    .unwrap_or_default()
}

fn collect_texture_views(
    env: &mut JNIEnv<'_>,
    view: &JObject<'_>,
    found: &mut Vec<GlobalRef>,
) -> JniResult<()> {
    if env.is_instance_of(view, "android/view/TextureView")? {
        found.push(env.new_global_ref(view)?);
        return Ok(());
    }
    if !env.is_instance_of(view, "android/view/ViewGroup")? {
        return Ok(());
    }
    let count = env.call_method(view, "getChildCount", "()I", &[])?.i()?;
    for index in 0..count {
        let child = env
            .call_method(
                view,
                "getChildAt",
                "(I)Landroid/view/View;",
                &[JValue::Int(index)],
            )?
            .l()?;
        if !child.is_null() {
            collect_texture_views(env, &child, found)?;
        }
        env.delete_local_ref(child)?;
    }
    Ok(())
}

fn sample(env: &mut JNIEnv<'_>, view: &GlobalRef) -> JniResult<PreviewSample> {
    let width = env.call_method(view, "getWidth", "()I", &[])?.i()?;
    let height = env.call_method(view, "getHeight", "()I", &[])?.i()?;
    let shown = env.call_method(view, "isShown", "()Z", &[])?.z()?;
    let mut sample = PreviewSample {
        width: width.max(0) as u32,
        height: height.max(0) as u32,
        shown,
        ..PreviewSample::default()
    };
    if !env.call_method(view, "isAvailable", "()Z", &[])?.z()? {
        return Ok(sample);
    }
    let texture = env
        .call_method(
            view,
            "getSurfaceTexture",
            "()Landroid/graphics/SurfaceTexture;",
            &[],
        )?
        .l()?;
    if !texture.is_null() {
        let timestamp = env.call_method(&texture, "getTimestamp", "()J", &[])?.j()?;
        sample.texture_timestamp = timestamp.max(0) as u64;
    }
    let bitmap = env
        .call_method(
            view,
            "getBitmap",
            "(II)Landroid/graphics/Bitmap;",
            &[JValue::Int(SAMPLE_EDGE), JValue::Int(SAMPLE_EDGE)],
        )?
        .l()?;
    if bitmap.is_null() {
        return Ok(sample);
    }
    let count = SAMPLE_EDGE * SAMPLE_EDGE;
    let array = env.new_int_array(count)?;
    env.call_method(
        &bitmap,
        "getPixels",
        "([IIIIIII)V",
        &[
            JValue::Object(&array),
            JValue::Int(0),
            JValue::Int(SAMPLE_EDGE),
            JValue::Int(0),
            JValue::Int(0),
            JValue::Int(SAMPLE_EDGE),
            JValue::Int(SAMPLE_EDGE),
        ],
    )?;
    let mut pixels = vec![0; count as usize];
    env.get_int_array_region(&array, 0, &mut pixels)?;
    env.call_method(&bitmap, "recycle", "()V", &[])?;
    let lumas = pixels.iter().map(|&argb| {
        let argb = argb as u32;
        let red = (argb >> 16) & 0xff;
        let green = (argb >> 8) & 0xff;
        let blue = argb & 0xff;
        (299 * red + 587 * green + 114 * blue) / 1000
    });
    sample.luma_min = lumas.clone().min().unwrap_or(0);
    sample.luma_max = lumas.max().unwrap_or(0);
    sample.checksum = pixels.iter().fold(FNV_OFFSET, |hash, &argb| {
        (hash ^ argb as u32).wrapping_mul(FNV_PRIME)
    });
    Ok(sample)
}
