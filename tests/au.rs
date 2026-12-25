//! macOS AUv2 integration tests. Bundle gain, spectral_compressor, crossover and
//! buffr_glitch first, then run `cargo test --test au -- --ignored`.
#![cfg(all(target_os = "macos", feature = "au"))]

use core_foundation::{base::TCFType, string::CFString};
use coreaudio_sys::*;
use std::{
    ffi::{c_void, CStr, CString},
    mem::{self, size_of},
    ptr, slice,
    sync::atomic::{AtomicU32, Ordering},
};

// AudioToolbox declares a variable-length AudioBufferList with one trailing
// buffer. Reserve space for the largest layout these tests request.
#[repr(C)]
#[derive(Default)]
struct Output {
    count: u32,
    buffers: [AudioBuffer; 2],
}

struct Input {
    pulls: [AtomicU32; 2],
    gain_test: bool,
}

unsafe extern "C" fn pull(
    context: *mut c_void,
    _: *mut AudioUnitRenderActionFlags,
    _: *const AudioTimeStamp,
    bus: u32,
    frames: u32,
    data: *mut AudioBufferList,
) -> OSStatus {
    let input = &*context.cast::<Input>();
    let Some(count) = input.pulls.get(bus as usize) else {
        return kAudio_ParamError;
    };
    count.fetch_add(1, Ordering::Relaxed);
    let buffers = ptr::addr_of_mut!((*data).mBuffers).cast::<AudioBuffer>();
    for i in 0..(*data).mNumberBuffers as usize {
        let buffer = &mut *buffers.add(i);
        if buffer.mData.is_null() || buffer.mDataByteSize < frames * 4 {
            return kAudio_ParamError;
        }
        let value = if input.gain_test {
            0.25 * (i + 1) as f32
        } else if bus == 0 {
            0.25
        } else {
            0.125
        };
        slice::from_raw_parts_mut(buffer.mData.cast::<f32>(), frames as usize).fill(value);
    }
    0
}

struct Host {
    unit: AudioUnit,
    // Stable callback address until AudioComponentInstanceDispose returns.
    input: Box<Input>,
    channels: u32,
}

impl Drop for Host {
    fn drop(&mut self) {
        let result = unsafe { AudioComponentInstanceDispose(self.unit) };
        if !std::thread::panicking() {
            assert_eq!(result, 0);
        }
    }
}

impl Host {
    fn new(name: &str, kind: u32, subtype: [u8; 4], manufacturer: [u8; 4]) -> Self {
        let path = std::env::var_os("CARGO_TARGET_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| "target".into())
            .join(format!("bundled/{name}.component/Contents/MacOS/{name}"));
        let path = CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
        // AudioComponentRegister keeps the factory for the process lifetime.
        // Leave the library loaded even after disposing the individual instance.
        let unit = unsafe {
            let lib = libc::dlopen(path.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL);
            if lib.is_null() {
                panic!(
                    "Could not load {name}. Bundle it first. {:?}",
                    CStr::from_ptr(libc::dlerror())
                );
            }
            let symbol = libc::dlsym(lib, c"NIHPlugAUFactory".as_ptr());
            assert!(!symbol.is_null(), "Missing factory for {name}");
            let desc = AudioComponentDescription {
                componentType: kind,
                componentSubType: u32::from_be_bytes(subtype),
                componentManufacturer: u32::from_be_bytes(manufacturer),
                ..Default::default()
            };
            let label = CFString::new(&format!("NIH: {name}"));
            let component = AudioComponentRegister(
                &desc,
                label.as_CFTypeRef().cast(),
                256,
                mem::transmute::<*mut c_void, AudioComponentFactoryFunction>(symbol),
            );
            assert!(!component.is_null(), "Could not register {name}");
            let mut unit = ptr::null_mut();
            assert_eq!(AudioComponentInstanceNew(component, &mut unit), 0);
            unit
        };
        Self {
            unit,
            input: Box::new(Input {
                pulls: Default::default(),
                gain_test: subtype == *b"NGai",
            }),
            channels: 2,
        }
    }

    // Callers must match the SDK's property type and ownership rules.
    unsafe fn get<T: Default>(&self, id: u32, scope: u32) -> T {
        let mut value = T::default();
        let mut size = size_of::<T>() as u32;
        assert_eq!(
            AudioUnitGetProperty(
                self.unit,
                id,
                scope,
                0,
                ptr::addr_of_mut!(value).cast(),
                &mut size
            ),
            0
        );
        assert_eq!(size as usize, size_of::<T>());
        value
    }

    unsafe fn set<T>(&self, id: u32, scope: u32, bus: u32, value: &T) {
        assert_eq!(
            AudioUnitSetProperty(
                self.unit,
                id,
                scope,
                bus,
                ptr::from_ref(value).cast(),
                size_of::<T>() as u32
            ),
            0
        );
    }

    fn connect(&self, bus: u32) {
        let callback = AURenderCallbackStruct {
            inputProc: Some(pull),
            inputProcRefCon: ptr::from_ref(&*self.input).cast_mut().cast(),
        };
        unsafe {
            self.set(
                kAudioUnitProperty_SetRenderCallback,
                kAudioUnitScope_Input,
                bus,
                &callback,
            );
        }
    }

    fn format(&mut self, channels: u32, rate: Option<f64>) {
        unsafe {
            let mut format: AudioStreamBasicDescription =
                self.get(kAudioUnitProperty_StreamFormat, kAudioUnitScope_Output);
            format.mChannelsPerFrame = channels;
            if let Some(rate) = rate {
                format.mSampleRate = rate;
            }
            for scope in [kAudioUnitScope_Output, kAudioUnitScope_Input] {
                self.set(kAudioUnitProperty_StreamFormat, scope, 0, &format);
            }
        }
        self.channels = channels;
    }

    // Copy the AU-owned output before the next render invalidates its pointers.
    fn render(&mut self, time: u32, bus: u32, frames: u32) -> Result<Vec<Vec<f32>>, OSStatus> {
        let stamp = AudioTimeStamp {
            mFlags: kAudioTimeStampSampleTimeValid,
            mSampleTime: time as f64,
            ..Default::default()
        };
        let mut out = Output {
            count: self.channels,
            ..Default::default()
        };
        let status = unsafe {
            AudioUnitRender(
                self.unit,
                &mut 0,
                &stamp,
                bus,
                frames,
                ptr::addr_of_mut!(out).cast(),
            )
        };
        if status != 0 {
            return Err(status);
        }
        assert_eq!(out.count, self.channels);
        Ok(out.buffers[..out.count as usize]
            .iter()
            .map(|buffer| {
                assert!(!buffer.mData.is_null());
                assert_eq!(buffer.mDataByteSize, frames * 4);
                unsafe {
                    slice::from_raw_parts(buffer.mData.cast::<f32>(), frames as usize).to_vec()
                }
            })
            .collect())
    }
}

#[test]
#[ignore = "requires the bundled gain Audio Unit"]
fn gain_state_and_sample_accurate_automation() {
    let mut host = Host::new("gain", kAudioUnitType_Effect, *b"NGai", *b"MoIs");
    let ids: [u32; 5] =
        unsafe { host.get(kAudioUnitProperty_ParameterList, kAudioUnitScope_Global) };
    let preset: CFDictionaryRef =
        unsafe { host.get(kAudioUnitProperty_ClassInfo, kAudioUnitScope_Global) };
    assert!(!preset.is_null());
    host.connect(0);
    for channels in 1..=2 {
        host.format(channels, Some(48000.));
        unsafe {
            assert_eq!(AudioUnitSetParameter(host.unit, ids[0], 0, 0, 0., 0), 0);
            assert_eq!(AudioUnitInitialize(host.unit), 0);
        }
        assert_eq!(
            host.render(0, 0, 4097).unwrap_err(),
            kAudioUnitErr_TooManyFramesToProcess
        );
        let quiet = host.render(0, 0, 128).unwrap();
        assert!((quiet[0][0] - 0.25 * 10_f32.powf(-1.5)).abs() < 1e-5);
        unsafe {
            host.set(
                kAudioUnitProperty_ClassInfo,
                kAudioUnitScope_Global,
                0,
                &preset,
            )
        }
        let restored = host.render(128, 0, 128).unwrap();
        for (i, channel) in restored.iter().enumerate() {
            assert!((channel[127] - 0.25 * (i + 1) as f32).abs() < 1e-5);
        }
        let mut change = AudioUnitParameterEvent {
            parameter: ids[0],
            eventType: kParameterEvent_Immediate,
            ..Default::default()
        };
        change.eventValues.immediate.bufferOffset = 64;
        change.eventValues.immediate.value = 0.;
        assert_eq!(
            unsafe { AudioUnitScheduleParameters(host.unit, &change, 1) },
            0
        );
        let automated = host.render(256, 0, 128).unwrap();
        assert!((automated[0][63] - 0.25).abs() < 1e-5);
        assert!(automated[0][127] < 0.24);
        assert_eq!(unsafe { AudioUnitUninitialize(host.unit) }, 0);
    }
    unsafe { CFRelease(preset.cast()) }
}

fn check_buses(name: &str, kind: u32, code: [u8; 4], inputs: u32, outputs: u32) {
    let mut host = Host::new(name, kind, code, *b"RvDH");
    for (scope, expected) in [
        (kAudioUnitScope_Input, inputs),
        (kAudioUnitScope_Output, outputs),
    ] {
        let count: u32 = unsafe { host.get(kAudioUnitProperty_ElementCount, scope) };
        assert_eq!(count, expected);
    }
    for bus in 0..inputs {
        host.connect(bus)
    }
    assert_eq!(unsafe { AudioUnitInitialize(host.unit) }, 0);
    for block in 0..12 {
        if kind == kAudioUnitType_MusicEffect {
            let status = if block % 2 == 0 { 0x90 } else { 0x80 };
            assert_eq!(
                unsafe { MusicDeviceMIDIEvent(host.unit, status, 60, 100, 32) },
                0
            );
        }
        for bus in 0..outputs {
            let audio = host.render(block * 512, bus, 512).unwrap();
            assert!(audio.iter().flatten().all(|sample| sample.is_finite()));
        }
    }
    // All output buses for one timestamp must share a single input pull.
    for count in &host.input.pulls[..inputs as usize] {
        assert_eq!(count.load(Ordering::Relaxed), 12);
    }
    if code == *b"SpCo" {
        // Switching to mono must resize the compressor's STFT ring buffers.
        assert_eq!(unsafe { AudioUnitUninitialize(host.unit) }, 0);
        host.format(1, None);
        assert_eq!(unsafe { AudioUnitInitialize(host.unit) }, 0);
        host.render(12 * 512, 0, 512).unwrap();
        assert_eq!(host.input.pulls[1].load(Ordering::Relaxed), 13);
    }
}

#[test]
#[ignore = "requires the bundled Spectral Compressor Audio Unit"]
fn sidechain_and_mono_reconfiguration() {
    check_buses("Spectral Compressor", kAudioUnitType_Effect, *b"SpCo", 2, 1)
}

#[test]
#[ignore = "requires the bundled Crossover Audio Unit"]
fn multiple_outputs() {
    check_buses("Crossover", kAudioUnitType_Effect, *b"Xovr", 1, 6)
}

#[test]
#[ignore = "requires the bundled Buffr Glitch Audio Unit"]
fn timed_midi() {
    check_buses("Buffr Glitch", kAudioUnitType_MusicEffect, *b"BGlc", 1, 1)
}
