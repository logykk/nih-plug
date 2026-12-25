//! AUv2 Cocoa view discovery and the editor-to-host connection.
#![allow(unexpected_cfgs)] // objc 0.2 checks cargo-clippy at the call site.
use super::*;
use cocoa_foundation::foundation::NSSize;
use core_foundation::{string::CFString, url::CFURL};
use coreaudio_sys::{
    kAUParameterListener_AnyParameter, kAudioUnitEvent_BeginParameterChangeGesture,
    kAudioUnitEvent_EndParameterChangeGesture, AUEventListenerNotify, AUParameterListenerNotify,
    AUParameterSet, AudioUnit, AudioUnitEvent, AudioUnitEvent__bindgen_ty_1, AudioUnitParameter,
};
use objc::{
    class,
    declare::{ClassDecl, MethodImplementation, ProtocolDecl},
    msg_send,
    runtime::{Class, Object, Protocol, Sel, YES},
    sel, sel_impl,
};
use std::{
    any::Any,
    collections::HashMap,
    ffi::{CStr, OsStr},
    os::unix::ffi::OsStrExt,
    path::Path,
    ptr,
    sync::{LazyLock, Weak},
};

#[link(name = "AppKit", kind = "framework")]
extern "C" {}

// Cocoa gives the view factory an opaque host AudioUnit, not our component pointer.
// Keep only weak entries and never call the editor while holding the registry lock.
trait ViewSource: Send + Sync {
    unsafe fn spawn(self: Arc<Self>, view: *mut Object) -> Option<Attachment>;
}
static UNITS: LazyLock<Mutex<HashMap<usize, Weak<dyn ViewSource>>>> =
    LazyLock::new(Default::default);

pub(super) fn register<P: AuPlugin>(instance: AudioUnit, unit: &Arc<Unit<P>>) {
    if unit.executor.editor.get().is_some() {
        unit.instance.store(instance, Ordering::Release);
        let source: Arc<dyn ViewSource> = unit.clone();
        UNITS
            .lock()
            .insert(instance as usize, Arc::downgrade(&source));
    }
}
pub(super) fn unregister<P: AuPlugin>(instance: AudioUnit, unit: &Unit<P>) {
    if !unit
        .instance
        .swap(ptr::null_mut(), Ordering::AcqRel)
        .is_null()
    {
        UNITS.lock().remove(&(instance as usize));
    }
}

struct Classes {
    factory: &'static Class,
    view: &'static Class,
}
static CLASSES: OnceLock<Classes> = OnceLock::new();

pub(super) unsafe fn view_info<P: AuPlugin>() -> Option<(CFURL, CFString)> {
    // Resolve the loaded executable, even when the host renames the .component.
    let mut image: libc::Dl_info = std::mem::zeroed();
    if libc::dladdr(view_info::<P> as *const () as *const c_void, &mut image) == 0
        || image.dli_fname.is_null()
    {
        return None;
    }
    let path = Path::new(OsStr::from_bytes(
        CStr::from_ptr(image.dli_fname).to_bytes(),
    ));
    let bundle = path.parent()?.parent()?.parent()?;
    let url = CFURL::from_path(bundle, true)?;
    let name = super::factory_class::name::<P>();
    let factory = Class::get(CStr::from_bytes_with_nul(&name).ok()?.to_str().ok()?)?;
    let classes = CLASSES.get_or_init(|| register_classes(image.dli_fbase as usize, factory));
    Some((url, CFString::new(classes.factory.name())))
}

// Objective-C class names are process-global, including across plugin bundles.
unsafe fn register_classes(image: usize, factory: &'static Class) -> Classes {
    let mut view = ClassDecl::new(&format!("NihPlugAUView_{image:x}"), class!(NSView)).unwrap();
    view.add_ivar::<*mut c_void>("nihAttachment");
    view.add_method(sel!(dealloc), dealloc as extern "C" fn(&mut Object, Sel));
    let view = view.register();
    let cls = factory as *const Class as *mut Class;
    let protocol = Protocol::get("AUCocoaUIBase").or_else(|| {
        let mut protocol = ProtocolDecl::new("AUCocoaUIBase")?;
        protocol.add_method_description::<(), u32>(sel!(interfaceVersion), true);
        protocol.add_method_description::<(*mut c_void, NSSize), *mut Object>(
            sel!(uiViewForAudioUnit:withSize:),
            true,
        );
        Some(protocol.register())
    });
    if let Some(protocol) = protocol {
        objc::runtime::class_addProtocol(cls, protocol);
    }
    objc::runtime::class_addMethod(
        cls,
        sel!(interfaceVersion),
        (version as extern "C" fn(&Object, Sel) -> u32).imp(),
        c"I@:".as_ptr(),
    );
    objc::runtime::class_addMethod(
        cls,
        sel!(uiViewForAudioUnit:withSize:),
        (create as extern "C" fn(&Object, Sel, *mut c_void, NSSize) -> *mut Object).imp(),
        c"@@:^v{CGSize=dd}".as_ptr(),
    );
    Classes { view, factory }
}
extern "C" fn version(_: &Object, _: Sel) -> u32 {
    0
}

extern "C" fn create(_: &Object, _: Sel, instance: *mut c_void, _size: NSSize) -> *mut Object {
    unsafe {
        let main: bool = msg_send![class!(NSThread), isMainThread];
        if !main {
            return ptr::null_mut();
        }
        let source = UNITS
            .lock()
            .get(&(instance as usize))
            .and_then(Weak::upgrade);
        let Some(source) = source else {
            return ptr::null_mut();
        };
        let Some(classes) = CLASSES.get() else {
            return ptr::null_mut();
        };
        let view: *mut Object = msg_send![classes.view, new];
        if view.is_null() {
            return view;
        }
        let Some(attachment) = source.spawn(view) else {
            let _: () = msg_send![view, release];
            return ptr::null_mut();
        };
        (*view).set_ivar(
            "nihAttachment",
            Box::into_raw(Box::new(attachment)).cast::<c_void>(),
        );
        msg_send![view, autorelease]
    }
}

struct Attachment {
    handle: Box<dyn Any + Send>,
    detach: Box<dyn FnOnce()>,
}
extern "C" fn dealloc(view: &mut Object, _: Sel) {
    unsafe {
        let attachment = *view.get_ivar::<*mut c_void>("nihAttachment");
        if !attachment.is_null() {
            let Attachment { handle, detach } = *Box::from_raw(attachment.cast::<Attachment>());
            detach();
            drop(handle);
        }
        let _: () = msg_send![super(view, class!(NSView)), dealloc];
    }
}

impl<P: AuPlugin> ViewSource for Unit<P> {
    unsafe fn spawn(self: Arc<Self>, view: *mut Object) -> Option<Attachment> {
        let editor = self.executor.editor.get()?;
        self.executor
            .view
            .compare_exchange(ptr::null_mut(), view, Ordering::AcqRel, Ordering::Acquire)
            .ok()?;
        let context = Arc::new(Gui { unit: self.clone() });
        let handle = {
            let editor = editor.lock();
            let (width, height) = editor.size();
            let _: () = msg_send![view,setPostsFrameChangedNotifications:YES];
            let _: () = msg_send![view,setFrameSize:NSSize::new(width as f64,height as f64)];
            editor.spawn(ParentWindowHandle::AppKitNsView(view.cast()), context)
        };
        Some(Attachment {
            handle,
            detach: Box::new(move || {
                self.executor.view.store(ptr::null_mut(), Ordering::Release);
            }),
        })
    }
}

struct Gui<P: AuPlugin> {
    unit: Arc<Unit<P>>,
}
impl<P: AuPlugin> Gui<P> {
    fn parameter(&self, param: ParamPtr) -> Option<AudioUnitParameter> {
        let instance = self.unit.instance.load(Ordering::Acquire);
        if instance.is_null() {
            return None;
        }
        let (id, _, _) = self.unit.map.iter().find(|(_, p, _)| *p == param)?;
        Some(AudioUnitParameter {
            mAudioUnit: instance,
            mParameterID: util::hash_param_id(id),
            mScope: 0,
            mElement: 0,
        })
    }
    unsafe fn gesture(&self, param: ParamPtr, kind: u32) {
        if let Some(parameter) = self.parameter(param) {
            let event = AudioUnitEvent {
                mEventType: kind,
                mArgument: AudioUnitEvent__bindgen_ty_1 {
                    mParameter: parameter,
                },
            };
            AUEventListenerNotify(ptr::null_mut(), ptr::null_mut(), &event);
        }
    }
}

impl<P: AuPlugin> GuiContext for Gui<P> {
    fn plugin_api(&self) -> PluginApi {
        PluginApi::Au
    }
    fn request_resize(&self) -> bool {
        let view = self.unit.executor.view.load(Ordering::Acquire);
        if view.is_null() || !self.unit.events.is_main_thread() {
            return false;
        }
        let Some(editor) = self.unit.executor.editor.get().and_then(|e| e.try_lock()) else {
            return false;
        };
        let (w, h) = editor.size();
        drop(editor);
        unsafe {
            let _: () = msg_send![view,setFrameSize:NSSize::new(w as f64,h as f64)];
        }
        true
    }
    unsafe fn raw_begin_set_parameter(&self, param: ParamPtr) {
        self.gesture(param, kAudioUnitEvent_BeginParameterChangeGesture)
    }
    unsafe fn raw_end_set_parameter(&self, param: ParamPtr) {
        self.gesture(param, kAudioUnitEvent_EndParameterChangeGesture)
    }
    unsafe fn raw_set_parameter_normalized(&self, param: ParamPtr, value: f32) {
        if let Some(parameter) = self.parameter(param) {
            AUParameterSet(ptr::null_mut(), ptr::null_mut(), &parameter, value, 0);
        }
    }
    fn get_state(&self) -> PluginState {
        unsafe {
            state::serialize_object::<P>(
                self.unit.params.clone(),
                self.unit.map.iter().map(|(id, p, _)| (id, *p)),
            )
        }
    }
    fn set_state(&self, state: PluginState) {
        let instance = self.unit.instance.load(Ordering::Acquire);
        unsafe {
            if !instance.is_null() && self.unit.restore(state) {
                let all = AudioUnitParameter {
                    mAudioUnit: instance,
                    mParameterID: kAUParameterListener_AnyParameter,
                    mScope: 0,
                    mElement: 0,
                };
                AUParameterListenerNotify(ptr::null_mut(), ptr::null_mut(), &all);
            }
        }
    }
}
