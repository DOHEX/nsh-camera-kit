use ndk_sys as sys;
use nsh::jni::JNIEnv;
use nsh::jni::errors::Result as JniResult;
use nsh::jni::objects::{GlobalRef, JObject, JValue};
use nsh::proxy::{self, Proxy};

use super::capture::Size;
use super::handles::{Handle, Owned};

const SURFACE_TEXTURE_LISTENER: &str = "android.view.TextureView$SurfaceTextureListener";
const MATCH_PARENT: i32 = -1;

pub(crate) enum TextureEvent {
    Available(GlobalRef),
    Updated,
    Destroyed,
}

pub(crate) struct PreviewView {
    layout: GlobalRef,
    texture_view: GlobalRef,
    _listener: Proxy,
}

impl PreviewView {
    pub(crate) fn new(
        env: &mut JNIEnv<'_>,
        android_context: &GlobalRef,
        on_event: impl Fn(&mut JNIEnv<'_>, TextureEvent) + Send + Sync + 'static,
    ) -> JniResult<Self> {
        let context = JValue::Object(android_context.as_obj());
        let layout = env.new_object(
            "android/widget/FrameLayout",
            "(Landroid/content/Context;)V",
            &[context],
        )?;
        let texture_view = env.new_object(
            "android/view/TextureView",
            "(Landroid/content/Context;)V",
            &[context],
        )?;
        let params = env.new_object(
            "android/widget/FrameLayout$LayoutParams",
            "(II)V",
            &[JValue::Int(MATCH_PARENT), JValue::Int(MATCH_PARENT)],
        )?;
        env.call_method(
            &layout,
            "addView",
            "(Landroid/view/View;Landroid/view/ViewGroup$LayoutParams;)V",
            &[JValue::Object(&texture_view), JValue::Object(&params)],
        )?;
        let listener = proxy::implement(
            env,
            &[SURFACE_TEXTURE_LISTENER],
            move |env, method, args| match method {
                "onSurfaceTextureAvailable" => {
                    let texture = env.get_object_array_element(args, 0)?;
                    let texture = env.new_global_ref(texture)?;
                    on_event(env, TextureEvent::Available(texture));
                    Ok(None)
                }
                "onSurfaceTextureUpdated" => {
                    on_event(env, TextureEvent::Updated);
                    Ok(None)
                }
                "onSurfaceTextureDestroyed" => {
                    on_event(env, TextureEvent::Destroyed);
                    let released = env
                        .get_static_field("java/lang/Boolean", "TRUE", "Ljava/lang/Boolean;")?
                        .l()?;
                    Ok(Some(env.new_global_ref(released)?))
                }
                _ => Ok(None),
            },
        )?;
        env.call_method(
            &texture_view,
            "setSurfaceTextureListener",
            "(Landroid/view/TextureView$SurfaceTextureListener;)V",
            &[JValue::Object(listener.as_obj())],
        )?;
        Ok(Self {
            layout: env.new_global_ref(layout)?,
            texture_view: env.new_global_ref(texture_view)?,
            _listener: listener,
        })
    }

    pub(crate) fn view(&self) -> &GlobalRef {
        &self.layout
    }

    pub(crate) fn detach_listener(&self, env: &mut JNIEnv<'_>) -> JniResult<()> {
        env.call_method(
            &self.texture_view,
            "setSurfaceTextureListener",
            "(Landroid/view/TextureView$SurfaceTextureListener;)V",
            &[JValue::Object(&JObject::null())],
        )
        .map(drop)
    }
}

pub(crate) struct PreviewSurface {
    window: Option<Owned<sys::ANativeWindow>>,
    surface: GlobalRef,
}

impl PreviewSurface {
    pub(crate) fn new(env: &mut JNIEnv<'_>, texture: &GlobalRef, size: Size) -> JniResult<Self> {
        env.call_method(
            texture,
            "setDefaultBufferSize",
            "(II)V",
            &[JValue::Int(size.width), JValue::Int(size.height)],
        )?;
        let surface = env.new_object(
            "android/view/Surface",
            "(Landroid/graphics/SurfaceTexture;)V",
            &[JValue::Object(texture.as_obj())],
        )?;
        // SAFETY: `env` is attached to this thread and `surface` is a live local reference
        // to an `android.view.Surface`; the window it returns carries its own reference.
        let window = unsafe {
            sys::ANativeWindow_fromSurface(env.get_raw().cast(), surface.as_raw().cast())
        };
        let surface = env.new_global_ref(surface)?;
        Handle::Surface.opened();
        // SAFETY: a window `ANativeWindow_fromSurface` acquired, released once by
        // `ANativeWindow_release`.
        let window = unsafe { Owned::new(window, sys::ANativeWindow_release, Handle::Window) };
        let preview = Self { window, surface };
        if preview.window.is_none() {
            return Err(nsh::jni::errors::Error::NullPtr(
                "ANativeWindow_fromSurface",
            ));
        }
        Ok(preview)
    }

    pub(crate) fn window(&self) -> *mut sys::ANativeWindow {
        self.window
            .as_ref()
            .map_or(std::ptr::null_mut(), Owned::as_ptr)
    }
}

impl Drop for PreviewSurface {
    fn drop(&mut self) {
        drop(self.window.take());
        let released = nsh::with_env(|env| {
            env.call_method(&self.surface, "release", "()V", &[])
                .map(drop)
        });
        if let Err(error) = released {
            log::warn!("nsh-camera-kit: the preview Surface was not released: {error}");
        }
        Handle::Surface.closed();
    }
}
