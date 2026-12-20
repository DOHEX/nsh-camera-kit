use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use nsh_core::JsonValue;
use nsh_core::element::{NativeEvent, from_json, native, to_json};
use nsh_core::prelude::*;

use crate::backend::is_surface_supported;
use crate::channel::EventChannel;
use crate::frame::Rotation;
use crate::geometry::{CameraViewFit, CameraViewMirror, ViewfinderGeometry};
use crate::session::{CameraSession, PreviewSnapshot};

pub(crate) const CAMERA_VIEW_NATIVE_COMPONENT: &str = "nsh-camera-kit/camera-view";

static NEXT_PREVIEW_VIEW_ID: AtomicU64 = AtomicU64::new(1);

/// Props of [`CameraView`].
#[derive(Clone, PartialEq, Props)]
pub struct CameraViewProps {
    /// The [`CameraSession`] whose live preview this view displays.
    pub session: Prop<CameraSession>,
    /// How the camera picture scales inside this view's bounds (`cover` by default).
    #[prop(default)]
    pub fit: Prop<CameraViewFit>,
    /// Horizontal mirroring policy (`auto` by default, mirroring front cameras).
    #[prop(default)]
    pub mirrored: Prop<CameraViewMirror>,
    /// Accessible name announced by screen readers for this camera preview surface.
    pub accessibility_label: Prop<Option<SharedString>>,
    /// Arbitrary NSH elements overlaid on top of the camera preview.
    pub children: Prop<Children>,
}

/// Events emitted by [`CameraView`].
#[derive(Debug, Clone, PartialEq, Event)]
#[non_exhaustive]
pub enum CameraViewEvent {
    /// Live [`ViewfinderGeometry`] changed due to layout, fit, mirroring, rotation, or active `CameraFormat` updates.
    #[args(event)]
    GeometryChange(ViewfinderGeometry),
}

/// Optional, unstyled preview surface displaying a [`CameraSession`] inside NSH's layout tree.
///
/// Mounting, unmounting, or overlapping multiple `CameraView` instances bound to the same
/// [`CameraSession`] hands off preview display cleanly without starting, stopping, or restarting
/// the underlying capture hardware. On unsupported targets (Web, GPUI, TUI), renders an empty
/// container preserving overlaid `children`.
#[component]
pub fn CameraView(props: CameraViewProps, cx: Scope<CameraViewEvent>) -> impl IntoElement {
    let supported = is_surface_supported();
    if !supported {
        return view()
            .relative()
            .optional_label(props.accessibility_label)
            .child(props.children);
    }

    let view_id = NEXT_PREVIEW_VIEW_ID.fetch_add(1, Ordering::Relaxed);
    let view_size = signal(None::<(f64, f64)>);
    let preview = signal(PreviewSnapshot::default());
    let native_rotation = signal(None::<Rotation>);
    let last_geometry = stored(None::<ViewfinderGeometry>);

    effect(move || {
        let session = props.session.get();
        let initial_fit = untracked(|| props.fit.get());
        let initial_mirror = untracked(|| props.mirrored.get());
        session.attach_preview(view_id, initial_fit, initial_mirror);
        let initial_snapshot = session.preview_snapshot();
        untracked(|| {
            preview.set(initial_snapshot);
            native_rotation.set(None);
        });

        let cancelled = Arc::new(AtomicBool::new(false));
        let channel = Arc::new(EventChannel::new());
        let observer_channel = channel.clone();
        let unregister = Arc::new(Mutex::new(Some(session.register_preview_observer(
            Arc::new(move |snapshot| {
                observer_channel.push(snapshot);
            }),
        ))));

        let task_cancelled = cancelled.clone();
        let task_channel = channel.clone();
        let task_unregister = unregister.clone();
        spawn(async move {
            while let Some(snapshot) = task_channel.next().await {
                if task_cancelled.load(Ordering::Acquire) {
                    break;
                }
                if !preview.try_set(snapshot) {
                    break;
                }
            }
            if let Some(cancel) = task_unregister
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .take()
            {
                cancel();
            }
        });

        cleanup(move || {
            cancelled.store(true, Ordering::Release);
            channel.close();
            if let Some(cancel) = unregister
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .take()
            {
                cancel();
            }
            session.detach_preview(view_id);
        });
    });

    effect(move || {
        let session = props.session.get();
        let fit = props.fit.get();
        let mirror = props.mirrored.get();
        session.update_preview(view_id, fit, mirror);
    });

    let effective_mirrored = computed(move || props.mirrored.get().resolve(preview.get().facing));

    effect(move || {
        let next = compute_geometry(
            view_size.get(),
            preview.get(),
            native_rotation.get(),
            props.fit.get(),
            effective_mirrored.get(),
        );
        let changed = last_geometry.with(|previous| {
            if *previous == next {
                false
            } else {
                *previous = next;
                true
            }
        });
        if changed && let Some(geometry) = next {
            cx.emit(CameraViewEvent::GeometryChange(geometry));
        }
    });

    view()
        .relative()
        .optional_label(props.accessibility_label)
        .on_layout(move |bounds: &Bounds<Points>| {
            let next = (
                f64::from(bounds.size.width.0),
                f64::from(bounds.size.height.0),
            );
            if view_size.get_untracked() != Some(next) {
                view_size.set(Some(next));
            }
        })
        .child(
            native(CAMERA_VIEW_NATIVE_COMPONENT)
                .absolute()
                .inset_0()
                .overflow_hidden()
                .pointer_events(PointerEvents::None)
                .accessibility_elements_hidden(true)
                .prop("viewId", JsonValue::from(view_id))
                .prop("sessionId", move || {
                    JsonValue::from(props.session.get().id())
                })
                .prop("fit", move || {
                    to_json(&props.fit.get()).unwrap_or_else(|_| JsonValue::from("cover"))
                })
                .prop("mirrored", move || {
                    JsonValue::from(effective_mirrored.get())
                })
                .on_native_event(move |event: &NativeEvent| {
                    if &*event.name == "rotation"
                        && let Ok(rotation) = from_json::<Rotation>(&event.data)
                    {
                        native_rotation.set(Some(rotation));
                    }
                }),
        )
        .child(props.children)
}

fn compute_geometry(
    view_size: Option<(f64, f64)>,
    preview: PreviewSnapshot,
    native_rotation: Option<Rotation>,
    fit: CameraViewFit,
    mirrored: bool,
) -> Option<ViewfinderGeometry> {
    let (view_width, view_height) = view_size?;
    let format = preview.format?;
    let rotation = native_rotation.unwrap_or(preview.rotation);
    ViewfinderGeometry::new(
        view_width,
        view_height,
        format.width,
        format.height,
        rotation,
        fit,
        mirrored,
    )
    .ok()
}
