use std::rc::Rc;
use std::sync::{Arc, Mutex, MutexGuard, Weak};

use nsh::jni::JNIEnv;
use nsh::jni::errors::Result as JniResult;
use nsh::jni::objects::{GlobalRef, JObject, JValue};
use nsh::proxy::{self, Proxy};
use nsh::{ComponentContext, Components, NativeComponent};
use nsh_core::JsonValue;

use super::display;
use super::surfaces::{self, PreviewContent};
use crate::backend::BackendSubscription;
use crate::geometry::CameraViewFit;
use crate::types::CameraFacing;
use crate::view::CAMERA_VIEW_NATIVE_COMPONENT;

const SURFACE_TEXTURE_LISTENER: &str = "android.view.TextureView$SurfaceTextureListener";
const LAYOUT_CHANGE_LISTENER: &str = "android.view.View$OnLayoutChangeListener";
const RUNNABLE: &str = "java.lang.Runnable";
const MATCH_PARENT: i32 = -1;

pub(crate) fn register(components: &Components) {
    components.register(
        CAMERA_VIEW_NATIVE_COMPONENT,
        Rc::new(|context: ComponentContext| -> Box<dyn NativeComponent> {
            match context.with_env(|env| CameraViewComponent::new(env, &context)) {
                Ok(component) => Box::new(component),
                Err(error) => {
                    panic!("nsh-camera-kit: the CameraView TextureView was not created: {error}")
                }
            }
        }),
    );
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Affine {
    a: f64,
    b: f64,
    c: f64,
    d: f64,
    tx: f64,
    ty: f64,
}

impl Affine {
    const fn translate(x: f64, y: f64) -> Self {
        Self {
            a: 1.0,
            b: 0.0,
            c: 0.0,
            d: 1.0,
            tx: x,
            ty: y,
        }
    }

    const fn scale(x: f64, y: f64) -> Self {
        Self {
            a: x,
            b: 0.0,
            c: 0.0,
            d: y,
            tx: 0.0,
            ty: 0.0,
        }
    }

    fn rotate(degrees: f64) -> Self {
        let (sin, cos) = degrees.to_radians().sin_cos();
        Self {
            a: cos,
            b: sin,
            c: -sin,
            d: cos,
            tx: 0.0,
            ty: 0.0,
        }
    }

    fn then(self, next: Self) -> Self {
        Self {
            a: next.a * self.a + next.c * self.b,
            b: next.b * self.a + next.d * self.b,
            c: next.a * self.c + next.c * self.d,
            d: next.b * self.c + next.d * self.d,
            tx: next.a * self.tx + next.c * self.ty + next.tx,
            ty: next.b * self.tx + next.d * self.ty + next.ty,
        }
    }

    fn values(self) -> [f32; 9] {
        [
            self.a as f32,
            self.c as f32,
            self.tx as f32,
            self.b as f32,
            self.d as f32,
            self.ty as f32,
            0.0,
            0.0,
            1.0,
        ]
    }
}

fn texture_transform(
    view_width: f64,
    view_height: f64,
    content: PreviewContent,
    display_degrees: i32,
    fit: CameraViewFit,
    mirrored: bool,
) -> Affine {
    let sideways = content.sensor_orientation.rem_euclid(180) != 0;
    let (buffer_width, buffer_height) = (f64::from(content.width), f64::from(content.height));
    let (natural_width, natural_height) = if sideways {
        (buffer_height, buffer_width)
    } else {
        (buffer_width, buffer_height)
    };
    let turned = display_degrees.rem_euclid(180) != 0;
    let (shown_width, shown_height) = if turned {
        (natural_height, natural_width)
    } else {
        (natural_width, natural_height)
    };
    let scale_x = view_width / shown_width;
    let scale_y = view_height / shown_height;
    let scale = match fit {
        CameraViewFit::Contain => scale_x.min(scale_y),
        _ => scale_x.max(scale_y),
    };
    let mirrored_by_camera = content.facing == CameraFacing::Front;
    let flip = if mirrored == mirrored_by_camera {
        1.0
    } else {
        -1.0
    };
    let (center_x, center_y) = (view_width / 2.0, view_height / 2.0);
    Affine::translate(-center_x, -center_y)
        .then(Affine::scale(
            natural_width / view_width,
            natural_height / view_height,
        ))
        .then(Affine::rotate(-f64::from(display_degrees)))
        .then(Affine::scale(flip * scale, scale))
        .then(Affine::translate(center_x, center_y))
}

struct ViewState {
    view_id: Option<u64>,
    fit: CameraViewFit,
    mirrored: bool,
    texture: Option<GlobalRef>,
    destroyed: bool,
}

struct ViewShared {
    texture_view: GlobalRef,
    relayout: Mutex<Option<GlobalRef>>,
    state: Mutex<ViewState>,
}

impl ViewShared {
    fn lock(&self) -> MutexGuard<'_, ViewState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn request_transform(&self) {
        let runnable = self
            .relayout
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let Some(runnable) = runnable else {
            return;
        };
        let posted = nsh::with_env(|env| {
            env.call_method(
                &self.texture_view,
                "post",
                "(Ljava/lang/Runnable;)Z",
                &[JValue::Object(runnable.as_obj())],
            )
            .map(drop)
        });
        if let Err(error) = posted {
            log::warn!("nsh-camera-kit: the preview transform was not scheduled: {error}");
        }
    }

    fn apply_transform(&self, env: &mut JNIEnv<'_>) -> JniResult<()> {
        let (view_id, fit, mirrored, destroyed) = {
            let state = self.lock();
            (state.view_id, state.fit, state.mirrored, state.destroyed)
        };
        let Some(content) = view_id.and_then(surfaces::content) else {
            return Ok(());
        };
        if destroyed {
            return Ok(());
        }
        let width = env
            .call_method(&self.texture_view, "getWidth", "()I", &[])?
            .i()?;
        let height = env
            .call_method(&self.texture_view, "getHeight", "()I", &[])?
            .i()?;
        if width <= 0 || height <= 0 || content.width == 0 || content.height == 0 {
            return Ok(());
        }
        let transform = texture_transform(
            f64::from(width),
            f64::from(height),
            content,
            display::rotation_degrees(),
            fit,
            mirrored,
        );
        let values = env.new_float_array(9)?;
        env.set_float_array_region(&values, 0, &transform.values())?;
        let matrix = env.new_object("android/graphics/Matrix", "()V", &[])?;
        env.call_method(&matrix, "setValues", "([F)V", &[JValue::Object(&values)])?;
        env.call_method(
            &self.texture_view,
            "setTransform",
            "(Landroid/graphics/Matrix;)V",
            &[JValue::Object(&matrix)],
        )?;
        Ok(())
    }

    fn texture_available(&self, texture: GlobalRef) {
        let view_id = {
            let mut state = self.lock();
            state.texture = Some(texture.clone());
            state.view_id
        };
        if let Some(view_id) = view_id {
            surfaces::publish_texture(view_id, Some(texture));
        }
    }

    fn texture_destroyed(&self) {
        let view_id = {
            let mut state = self.lock();
            state.texture = None;
            state.view_id
        };
        if let Some(view_id) = view_id {
            surfaces::publish_texture(view_id, None);
        }
    }

    fn set_view_id(self: &Arc<Self>, view_id: Option<u64>) {
        let (previous, texture) = {
            let mut state = self.lock();
            if state.view_id == view_id {
                return;
            }
            (
                std::mem::replace(&mut state.view_id, view_id),
                state.texture.clone(),
            )
        };
        if let Some(previous) = previous {
            surfaces::forget_view(previous);
        }
        let Some(view_id) = view_id else {
            return;
        };
        let watching = Arc::downgrade(self);
        surfaces::watch_view(view_id, move || {
            if let Some(shared) = watching.upgrade() {
                shared.request_transform();
            }
        });
        if texture.is_some() {
            surfaces::publish_texture(view_id, texture);
        }
        self.request_transform();
    }
}

struct CameraViewComponent {
    layout: GlobalRef,
    shared: Arc<ViewShared>,
    _texture_listener: Proxy,
    layout_listener: Proxy,
    relayout: Proxy,
    _display: BackendSubscription,
}

impl CameraViewComponent {
    fn new(env: &mut JNIEnv<'_>, context: &ComponentContext) -> JniResult<Self> {
        let android = JValue::Object(context.android_context().as_obj());
        let layout = env.new_object(
            "android/widget/FrameLayout",
            "(Landroid/content/Context;)V",
            &[android],
        )?;
        let texture_view = env.new_object(
            "android/view/TextureView",
            "(Landroid/content/Context;)V",
            &[android],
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
        let shared = Arc::new(ViewShared {
            texture_view: env.new_global_ref(&texture_view)?,
            relayout: Mutex::new(None),
            state: Mutex::new(ViewState {
                view_id: None,
                fit: CameraViewFit::Cover,
                mirrored: false,
                texture: None,
                destroyed: false,
            }),
        });
        let relayout = proxy::implement(env, &[RUNNABLE], {
            let shared = Arc::downgrade(&shared);
            move |env, method, _args| {
                if method == "run" {
                    transform_now(env, &shared)?;
                }
                Ok(None)
            }
        })?;
        *shared
            .relayout
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) =
            Some(env.new_global_ref(relayout.as_obj())?);
        let texture_listener = proxy::implement(env, &[SURFACE_TEXTURE_LISTENER], {
            let shared = Arc::downgrade(&shared);
            move |env, method, args| texture_event(env, &shared, method, args)
        })?;
        env.call_method(
            &texture_view,
            "setSurfaceTextureListener",
            "(Landroid/view/TextureView$SurfaceTextureListener;)V",
            &[JValue::Object(texture_listener.as_obj())],
        )?;
        let layout_listener = proxy::implement(env, &[LAYOUT_CHANGE_LISTENER], {
            let shared = Arc::downgrade(&shared);
            move |env, method, _args| {
                if method == "onLayoutChange" {
                    transform_now(env, &shared)?;
                }
                Ok(None)
            }
        })?;
        env.call_method(
            &texture_view,
            "addOnLayoutChangeListener",
            "(Landroid/view/View$OnLayoutChangeListener;)V",
            &[JValue::Object(layout_listener.as_obj())],
        )?;
        let rotated = Arc::downgrade(&shared);
        let display = display::watch(move |_| {
            if let Some(shared) = rotated.upgrade() {
                shared.request_transform();
            }
        });
        Ok(Self {
            layout: env.new_global_ref(layout)?,
            shared,
            _texture_listener: texture_listener,
            layout_listener,
            relayout,
            _display: display,
        })
    }

    fn detach(&self, env: &mut JNIEnv<'_>) {
        let null = JObject::null();
        let detachments = [
            (
                "setSurfaceTextureListener",
                "(Landroid/view/TextureView$SurfaceTextureListener;)V",
                &null,
            ),
            (
                "removeOnLayoutChangeListener",
                "(Landroid/view/View$OnLayoutChangeListener;)V",
                self.layout_listener.as_obj(),
            ),
            (
                "removeCallbacks",
                "(Ljava/lang/Runnable;)Z",
                self.relayout.as_obj(),
            ),
        ];
        for (method, signature, argument) in detachments {
            let detached = env.call_method(
                &self.shared.texture_view,
                method,
                signature,
                &[JValue::Object(argument)],
            );
            if let Err(error) = detached {
                log::warn!("nsh-camera-kit: TextureView.{method} failed while detaching: {error}");
            }
        }
    }
}

fn transform_now(env: &mut JNIEnv<'_>, shared: &Weak<ViewShared>) -> JniResult<()> {
    match shared.upgrade() {
        Some(shared) => shared.apply_transform(env),
        None => Ok(()),
    }
}

fn texture_event(
    env: &mut JNIEnv<'_>,
    shared: &Weak<ViewShared>,
    method: &str,
    args: &nsh::jni::objects::JObjectArray<'_>,
) -> JniResult<Option<GlobalRef>> {
    let Some(shared) = shared.upgrade() else {
        return released(env, method);
    };
    match method {
        "onSurfaceTextureAvailable" => {
            let texture = env.get_object_array_element(args, 0)?;
            let texture = env.new_global_ref(texture)?;
            shared.texture_available(texture);
            shared.apply_transform(env)?;
            Ok(None)
        }
        "onSurfaceTextureSizeChanged" => {
            shared.apply_transform(env)?;
            Ok(None)
        }
        "onSurfaceTextureDestroyed" => {
            shared.texture_destroyed();
            released(env, method)
        }
        _ => Ok(None),
    }
}

fn released(env: &mut JNIEnv<'_>, method: &str) -> JniResult<Option<GlobalRef>> {
    if method != "onSurfaceTextureDestroyed" {
        return Ok(None);
    }
    let released = env
        .get_static_field("java/lang/Boolean", "TRUE", "Ljava/lang/Boolean;")?
        .l()?;
    Ok(Some(env.new_global_ref(released)?))
}

impl NativeComponent for CameraViewComponent {
    fn view(&self) -> &GlobalRef {
        &self.layout
    }

    fn set_prop(&mut self, _env: &mut JNIEnv<'_>, name: &str, value: Option<&JsonValue>) {
        match name {
            "viewId" => {
                let view_id = value.and_then(JsonValue::as_u64);
                self.shared.set_view_id(view_id);
            }
            "fit" => {
                let fit = match value.and_then(JsonValue::as_str) {
                    Some("contain") => CameraViewFit::Contain,
                    _ => CameraViewFit::Cover,
                };
                self.shared.lock().fit = fit;
                self.shared.request_transform();
            }
            "mirrored" => {
                self.shared.lock().mirrored = value.and_then(JsonValue::as_bool).unwrap_or(false);
                self.shared.request_transform();
            }
            _ => {}
        }
    }

    fn destroy(&mut self, env: &mut JNIEnv<'_>) {
        self.detach(env);
        let view_id = {
            let mut state = self.shared.lock();
            state.destroyed = true;
            state.texture = None;
            state.view_id.take()
        };
        if let Some(view_id) = view_id {
            surfaces::forget_view(view_id);
        }
        self.shared
            .relayout
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
    }
}
