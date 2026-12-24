use std::panic::catch_unwind;
use std::sync::atomic::{AtomicI32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use nsh::jni::JNIEnv;
use nsh::jni::errors::Result as JniResult;
use nsh::jni::objects::{GlobalRef, JObject, JValue};
use nsh::proxy::{self, Proxy};

use crate::backend::BackendSubscription;

const DISPLAY_LISTENER: &str = "android.hardware.display.DisplayManager$DisplayListener";
const DEFAULT_DISPLAY: i32 = 0;
const QUARTER_TURN: i32 = 90;

type RotationWatcher = Arc<dyn Fn(i32) + Send + Sync>;

static ROTATION: AtomicI32 = AtomicI32::new(0);
static NEXT_WATCHER: AtomicU64 = AtomicU64::new(1);
static WATCHERS: Mutex<Vec<(u64, RotationWatcher)>> = Mutex::new(Vec::new());

struct Listening {
    _displays: GlobalRef,
    _listener: Proxy,
}

fn watchers() -> MutexGuard<'static, Vec<(u64, RotationWatcher)>> {
    WATCHERS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub(crate) fn rotation_degrees() -> i32 {
    ensure_listening();
    ROTATION.load(Ordering::Acquire)
}

pub(crate) fn watch(watcher: impl Fn(i32) + Send + Sync + 'static) -> BackendSubscription {
    ensure_listening();
    let id = NEXT_WATCHER.fetch_add(1, Ordering::Relaxed);
    watchers().push((id, Arc::new(watcher)));
    BackendSubscription::new(move || watchers().retain(|(entry, _)| *entry != id))
}

fn refresh(env: &mut JNIEnv<'_>, displays: &JObject<'_>) -> JniResult<()> {
    let display = env
        .call_method(
            displays,
            "getDisplay",
            "(I)Landroid/view/Display;",
            &[JValue::Int(DEFAULT_DISPLAY)],
        )?
        .l()?;
    if display.is_null() {
        return Ok(());
    }
    let surface_rotation = env.call_method(&display, "getRotation", "()I", &[])?.i()?;
    let degrees = surface_rotation.rem_euclid(4) * QUARTER_TURN;
    if ROTATION.swap(degrees, Ordering::AcqRel) == degrees {
        return Ok(());
    }
    let notified: Vec<RotationWatcher> = watchers()
        .iter()
        .map(|(_, watcher)| watcher.clone())
        .collect();
    for watcher in notified {
        watcher(degrees);
    }
    Ok(())
}

fn ensure_listening() {
    static LISTENING: OnceLock<Option<Listening>> = OnceLock::new();
    LISTENING.get_or_init(|| {
        let listening = nsh::with_env(listen);
        match listening {
            Ok(listening) => listening,
            Err(error) => {
                log::warn!("nsh-camera-kit: the display rotation is not observed: {error}");
                None
            }
        }
    });
}

fn listen(env: &mut JNIEnv<'_>) -> JniResult<Option<Listening>> {
    let Ok(android) = catch_unwind(ndk_context::android_context) else {
        return Ok(None);
    };
    // SAFETY: NSH sets `ndk-context` to a global reference of the application `Context` that
    // it never deletes, so the borrowed object stays valid for the process.
    let context = unsafe { JObject::from_raw(android.context().cast()) };
    let service = env.new_string("display")?;
    let displays = env
        .call_method(
            &context,
            "getSystemService",
            "(Ljava/lang/String;)Ljava/lang/Object;",
            &[JValue::Object(&service)],
        )?
        .l()?;
    if displays.is_null() {
        return Ok(None);
    }
    let displays = env.new_global_ref(displays)?;
    refresh(env, displays.as_obj())?;
    let observed = displays.clone();
    let listener = proxy::implement(env, &[DISPLAY_LISTENER], move |env, method, _args| {
        if method == "onDisplayChanged" {
            refresh(env, observed.as_obj())?;
        }
        Ok(None)
    })?;
    let looper = env
        .call_static_method(
            "android/os/Looper",
            "getMainLooper",
            "()Landroid/os/Looper;",
            &[],
        )?
        .l()?;
    let handler = env.new_object(
        "android/os/Handler",
        "(Landroid/os/Looper;)V",
        &[JValue::Object(&looper)],
    )?;
    env.call_method(
        displays.as_obj(),
        "registerDisplayListener",
        "(Landroid/hardware/display/DisplayManager$DisplayListener;Landroid/os/Handler;)V",
        &[JValue::Object(listener.as_obj()), JValue::Object(&handler)],
    )?;
    Ok(Some(Listening {
        _displays: displays,
        _listener: listener,
    }))
}
