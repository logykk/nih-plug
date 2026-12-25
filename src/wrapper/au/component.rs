//! AudioComponent entry points. Only the interface and host callbacks cross the C ABI.
#![allow(non_upper_case_globals)] // SDK constants in match patterns

use super::{MidiEvent, Parameter, Unit};
use crate::prelude::{AuPlugin, MidiConfig};
use core_foundation::string::CFString;
use coreaudio_sys::*;
use parking_lot::Mutex;
use std::{
    ffi::c_void,
    mem::{size_of, transmute},
    ptr,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};

#[path = "properties.rs"]
mod properties;
#[path = "render.rs"]
mod render;
use render::{Events, Renderer};

#[derive(Default, Clone, Copy)]
struct Input {
    callback: AURenderCallbackStruct,
    connection: AudioUnitConnection,
}

#[derive(Clone, Copy)]
struct Listener {
    id: u32,
    callback: AudioUnitPropertyListenerProc,
    context: *mut c_void,
}

struct Config {
    input: AudioStreamBasicDescription,
    output: AudioStreamBasicDescription,
    maximum: u32,
    preset: CFString,
}

// AudioComponent passes the address of the first field back as the instance
// pointer. Host calls may overlap, including reentrant calls from notifications.
#[repr(C)]
pub(super) struct Component<P: AuPlugin> {
    interface: AudioComponentPlugInInterface,
    instance: AudioComponentInstance,
    desc: AudioComponentDescription,
    unit: Arc<Unit<P>>,
    layouts: Vec<AUChannelInfo>,
    parameters: Vec<Parameter>,
    config: Mutex<Config>,
    inputs: Vec<Mutex<Input>>,
    outputs: usize,
    listeners: Mutex<Vec<Listener>>,
    notifications: Mutex<Arc<Vec<AURenderCallbackStruct>>>,
    initialized: AtomicBool,
    bypass: AtomicBool,
    renderer: Mutex<Option<Renderer>>,
    events: Mutex<Events>,
}

impl<P: AuPlugin> Component<P> {
    pub(super) fn create(
        desc: AudioComponentDescription,
        unit: Unit<P>,
        channels: Vec<u32>,
        inputs: usize,
        outputs: usize,
        parameters: Vec<Parameter>,
    ) -> *mut c_void {
        let format = AudioStreamBasicDescription {
            mSampleRate: 44100.,
            mFormatID: kAudioFormatLinearPCM,
            mFormatFlags: kAudioFormatFlagsNativeFloatPacked | kAudioFormatFlagIsNonInterleaved,
            mBytesPerPacket: 4,
            mFramesPerPacket: 1,
            mBytesPerFrame: 4,
            mChannelsPerFrame: channels[0],
            mBitsPerChannel: 32,
            mReserved: 0,
        };
        let layouts = channels
            .into_iter()
            .map(|n| AUChannelInfo {
                inChannels: n as i16,
                outChannels: n as i16,
            })
            .collect();
        Box::into_raw(Box::new(Self {
            interface: AudioComponentPlugInInterface {
                Open: Some(Self::open),
                Close: Some(Self::close),
                Lookup: Some(Self::lookup),
                reserved: ptr::null_mut(),
            },
            instance: ptr::null_mut(),
            desc,
            unit: Arc::new(unit),
            layouts,
            parameters,
            config: Mutex::new(Config {
                input: format,
                output: format,
                maximum: 4096,
                preset: CFString::new("Default"),
            }),
            inputs: (0..inputs).map(|_| Mutex::default()).collect(),
            outputs,
            listeners: Mutex::default(),
            notifications: Mutex::default(),
            initialized: AtomicBool::new(false),
            bypass: AtomicBool::new(false),
            renderer: Mutex::default(),
            events: Mutex::default(),
        }))
        .cast()
    }

    unsafe extern "C" fn open(this: *mut c_void, instance: AudioComponentInstance) -> OSStatus {
        let component = &mut *this.cast::<Self>();
        component.instance = instance;
        super::gui::register(instance, &component.unit);
        0
    }
    unsafe extern "C" fn close(this: *mut c_void) -> OSStatus {
        let component = Box::from_raw(this.cast::<Self>());
        super::gui::unregister(component.instance, &component.unit);
        component.unit.deactivate();
        0
    }

    unsafe extern "C" fn lookup(selector: i16) -> AudioComponentMethod {
        // AudioComponentMethod erases each selector's distinct signature. Only
        // AudioToolbox invokes the returned function, using the selector's ABI.
        let method = match selector as u32 {
            kAudioUnitInitializeSelect => Self::initialize as *const (),
            kAudioUnitUninitializeSelect => Self::uninitialize as *const (),
            kAudioUnitResetSelect => Self::reset as *const (),
            kAudioUnitGetPropertyInfoSelect => Self::info as *const (),
            kAudioUnitGetPropertySelect => Self::get_property as *const (),
            kAudioUnitSetPropertySelect => Self::set_property as *const (),
            kAudioUnitGetParameterSelect => Self::get_parameter as *const (),
            kAudioUnitSetParameterSelect => Self::set_parameter as *const (),
            kAudioUnitScheduleParametersSelect => Self::schedule as *const (),
            kAudioUnitRenderSelect => Self::render as *const (),
            kAudioUnitAddPropertyListenerSelect => Self::listen as *const (),
            kAudioUnitRemovePropertyListenerSelect => Self::remove_all as *const (),
            kAudioUnitRemovePropertyListenerWithUserDataSelect => Self::unlisten as *const (),
            kAudioUnitAddRenderNotifySelect => Self::add_notify as *const (),
            kAudioUnitRemoveRenderNotifySelect => Self::remove_notify as *const (),
            kMusicDeviceMIDIEventSelect if P::MIDI_INPUT != MidiConfig::None => {
                Self::midi as *const ()
            }
            _ => return None,
        };
        transmute::<*const (), AudioComponentMethod>(method)
    }

    extern "C" fn initialize(&self) -> OSStatus {
        let mut renderer = self.renderer.lock();
        if renderer.is_some() {
            return 0;
        }
        let cfg = self.config.lock();
        let width = cfg.output.mChannelsPerFrame;
        if cfg.input.mChannelsPerFrame != width || cfg.input.mSampleRate != cfg.output.mSampleRate {
            return kAudioUnitErr_FormatNotSupported;
        }
        if !self
            .unit
            .initialize(cfg.output.mSampleRate as f32, cfg.maximum, width)
        {
            return kAudioUnitErr_FailedInitialization;
        }
        *renderer = Some(Renderer::new(
            width as usize,
            self.inputs.len() + self.outputs - 1,
            cfg.maximum,
        ));
        self.initialized.store(true, Ordering::Release);
        0
    }
    extern "C" fn uninitialize(&self) -> OSStatus {
        let mut renderer = self.renderer.lock();
        self.initialized.store(false, Ordering::Release);
        self.unit.deactivate();
        *renderer = None;
        self.events.lock().clear();
        0
    }
    extern "C" fn reset(&self, _scope: u32, _bus: u32) -> OSStatus {
        if let Some(renderer) = self.renderer.lock().as_mut() {
            renderer.last = None;
            self.unit.reset();
        }
        self.events.lock().clear();
        0
    }
    fn index(&self, id: u32) -> Option<usize> {
        self.parameters.iter().position(|p| p.id == id)
    }
    unsafe extern "C" fn get_parameter(
        &self,
        id: u32,
        scope: u32,
        bus: u32,
        value: *mut f32,
    ) -> OSStatus {
        let Some(i) = self.index(id) else {
            return kAudioUnitErr_InvalidParameter;
        };
        if scope != 0 || bus != 0 || value.is_null() {
            return kAudioUnitErr_InvalidParameter;
        }
        *value = self.unit.get(i);
        0
    }
    unsafe extern "C" fn set_parameter(
        &self,
        id: u32,
        scope: u32,
        bus: u32,
        value: f32,
        offset: u32,
    ) -> OSStatus {
        let Some(i) = self.index(id) else {
            return kAudioUnitErr_InvalidParameter;
        };
        if scope != 0 || bus != 0 || !value.is_finite() {
            return kAudioUnitErr_InvalidParameter;
        }
        if offset != 0 && self.initialized.load(Ordering::Acquire) {
            let Some(mut events) = self.events.try_lock() else {
                return kAudioUnitErr_CannotDoInCurrentContext;
            };
            return events.queue(offset, i, value);
        }
        self.unit.set(i, value);
        0
    }
    extern "C" fn listen(
        &self,
        id: u32,
        callback: AudioUnitPropertyListenerProc,
        context: *mut c_void,
    ) -> OSStatus {
        if callback.is_none() {
            return kAudio_ParamError;
        }
        self.listeners.lock().push(Listener {
            id,
            callback,
            context,
        });
        0
    }
    fn remove_listener(
        &self,
        id: u32,
        callback: AudioUnitPropertyListenerProc,
        context: Option<*mut c_void>,
    ) -> OSStatus {
        self.listeners.lock().retain(|l| {
            l.id != id
                || l.callback.map(|f| f as usize) != callback.map(|f| f as usize)
                || context.is_some_and(|p| p != l.context)
        });
        0
    }
    extern "C" fn unlisten(
        &self,
        id: u32,
        callback: AudioUnitPropertyListenerProc,
        context: *mut c_void,
    ) -> OSStatus {
        self.remove_listener(id, callback, Some(context))
    }
    extern "C" fn remove_all(&self, id: u32, callback: AudioUnitPropertyListenerProc) -> OSStatus {
        self.remove_listener(id, callback, None)
    }
    extern "C" fn add_notify(&self, callback: AURenderCallback, context: *mut c_void) -> OSStatus {
        if callback.is_none() {
            return kAudio_ParamError;
        }
        Arc::make_mut(&mut self.notifications.lock()).push(AURenderCallbackStruct {
            inputProc: callback,
            inputProcRefCon: context,
        });
        0
    }
    extern "C" fn remove_notify(
        &self,
        callback: AURenderCallback,
        context: *mut c_void,
    ) -> OSStatus {
        Arc::make_mut(&mut self.notifications.lock()).retain(|n| {
            n.inputProc.map(|f| f as usize) != callback.map(|f| f as usize)
                || n.inputProcRefCon != context
        });
        0
    }
}
