use super::*;
use core_foundation::{
    base::{CFType, TCFType},
    data::CFData,
    dictionary::CFDictionary,
    number::CFNumber,
};

// Transfer a +1 reference for host-owned AU property results.
fn owned<T: TCFType>(value: T) -> *const c_void {
    let ptr = value.as_CFTypeRef();
    std::mem::forget(value);
    ptr
}

impl<P: AuPlugin> Component<P> {
    fn buses(&self, scope: u32) -> u32 {
        match scope {
            kAudioUnitScope_Input => self.inputs.len() as u32,
            kAudioUnitScope_Output => self.outputs as u32,
            _ => 1,
        }
    }

    fn property(&self, id: u32, scope: u32, bus: u32) -> Result<(u32, bool), OSStatus> {
        if scope > kAudioUnitScope_Output {
            return Err(kAudioUnitErr_InvalidScope);
        }
        if bus >= self.buses(scope) && id != kAudioUnitProperty_ParameterInfo {
            return Err(kAudioUnitErr_InvalidElement);
        }
        let (size, writable) = match id {
            kAudioUnitProperty_SampleRate => (size_of::<f64>(), true),
            kAudioUnitProperty_StreamFormat => (size_of::<AudioStreamBasicDescription>(), true),
            kAudioUnitProperty_ElementCount => (size_of::<u32>(), false),
            kAudioUnitProperty_ParameterList => (
                if scope == 0 {
                    self.parameters.len() * size_of::<u32>()
                } else {
                    0
                },
                false,
            ),
            kAudioUnitProperty_SetRenderCallback if scope != kAudioUnitScope_Output => {
                (size_of::<AURenderCallbackStruct>(), true)
            }
            kAudioUnitProperty_MakeConnection if scope != kAudioUnitScope_Output => {
                (size_of::<AudioUnitConnection>(), true)
            }
            _ if scope != 0 => return Err(kAudioUnitErr_InvalidScope),
            kAudioUnitProperty_CocoaUI if self.unit.executor.editor.get().is_some() => {
                (size_of::<AudioUnitCocoaViewInfo>(), false)
            }
            kAudioUnitProperty_PresentPreset => (size_of::<AUPreset>(), true),
            kAudioUnitProperty_ClassInfo => (size_of::<CFDictionaryRef>(), true),
            kAudioUnitProperty_Latency | kAudioUnitProperty_TailTime => (size_of::<f64>(), false),
            kAudioUnitProperty_MaximumFramesPerSlice | kAudioUnitProperty_BypassEffect => {
                (size_of::<u32>(), true)
            }
            kAudioUnitProperty_SupportedNumChannels => {
                (self.layouts.len() * size_of::<AUChannelInfo>(), false)
            }
            kAudioUnitProperty_ParameterInfo => {
                self.index(bus).ok_or(kAudioUnitErr_InvalidParameter)?;
                (size_of::<AudioUnitParameterInfo>(), false)
            }
            _ => return Err(kAudioUnitErr_InvalidProperty),
        };
        Ok((size as u32, writable))
    }
    pub(super) unsafe extern "C" fn info(
        &self,
        id: u32,
        scope: u32,
        bus: u32,
        size: *mut u32,
        writable: *mut u8,
    ) -> OSStatus {
        match self.property(id, scope, bus) {
            Ok((length, write)) => {
                if !size.is_null() {
                    *size = length
                }
                if !writable.is_null() {
                    *writable = write as u8
                }
                0
            }
            Err(err) => err,
        }
    }

    unsafe fn save_state(&self) -> Option<*const c_void> {
        let bytes = self.unit.save()?;
        let number = |n: u32| CFNumber::from(n as i32).into_CFType();
        let dict = CFDictionary::from_CFType_pairs(&[
            (CFString::new("version"), number(0)),
            (CFString::new("type"), number(self.desc.componentType)),
            (CFString::new("subtype"), number(self.desc.componentSubType)),
            (
                CFString::new("manufacturer"),
                number(self.desc.componentManufacturer),
            ),
            (
                CFString::new("data"),
                CFData::from_buffer(&bytes).into_CFType(),
            ),
            (CFString::new("name"), self.config.lock().preset.as_CFType()),
        ]);
        Some(owned(dict))
    }

    unsafe fn restore_state(&self, ptr: *const c_void) -> bool {
        if ptr.is_null() || CFGetTypeID(ptr) != CFDictionaryGetTypeID() {
            return false;
        }
        let dict = CFDictionary::<CFString, CFType>::wrap_under_get_rule(ptr.cast());
        let field = |key: &str| dict.find(CFString::new(key)).map(|v| (*v).clone());
        let matches = |key: &str, value: u32| {
            field(key)
                .and_then(|v| v.downcast::<CFNumber>())
                .and_then(|n| n.to_i32())
                == Some(value as i32)
        };
        if !matches("type", self.desc.componentType)
            || !matches("subtype", self.desc.componentSubType)
            || !matches("manufacturer", self.desc.componentManufacturer)
        {
            return false;
        }
        let Some(bytes) = field("data").and_then(|v| v.downcast::<CFData>()) else {
            return false;
        };
        if bytes.is_empty() || !self.unit.load(bytes.bytes()) {
            return false;
        }
        if let Some(name) = field("name").and_then(|v| v.downcast::<CFString>()) {
            self.config.lock().preset = name;
        }
        true
    }

    pub(super) unsafe extern "C" fn get_property(
        &self,
        id: u32,
        scope: u32,
        bus: u32,
        data: *mut c_void,
        size: *mut u32,
    ) -> OSStatus {
        let length = match self.property(id, scope, bus) {
            Ok((n, _)) => n,
            Err(err) => return err,
        };
        if size.is_null() || *size < length || (length > 0 && data.is_null()) {
            return kAudio_ParamError;
        }
        *size = length;
        if length == 0 {
            return 0;
        }
        // The host may supply a byte buffer with no additional alignment.
        unsafe fn put<T: Copy>(data: *mut c_void, value: T) {
            data.cast::<T>().write_unaligned(value)
        }
        match id {
            kAudioUnitProperty_CocoaUI => {
                let Some((url, name)) = super::super::gui::view_info::<P>() else {
                    return kAudioUnitErr_InvalidProperty;
                };
                put(
                    data,
                    AudioUnitCocoaViewInfo {
                        mCocoaAUViewBundleLocation: owned(url).cast(),
                        mCocoaAUViewClass: [owned(name).cast()],
                    },
                );
            }
            kAudioUnitProperty_PresentPreset => put(
                data,
                AUPreset {
                    presetNumber: -1,
                    presetName: owned(self.config.lock().preset.clone()).cast(),
                },
            ),
            kAudioUnitProperty_ClassInfo => {
                let Some(dict) = self.save_state() else {
                    return kAudioUnitErr_InvalidPropertyValue;
                };
                put(data, dict);
            }
            kAudioUnitProperty_SampleRate | kAudioUnitProperty_StreamFormat => {
                let cfg = self.config.lock();
                let format = if scope == kAudioUnitScope_Input {
                    cfg.input
                } else {
                    cfg.output
                };
                if id == kAudioUnitProperty_SampleRate {
                    put(data, format.mSampleRate)
                } else {
                    put(data, format)
                }
            }
            kAudioUnitProperty_ElementCount => put(data, self.buses(scope)),
            kAudioUnitProperty_TailTime => put(
                data,
                self.unit.tail() as f64 / self.config.lock().output.mSampleRate,
            ),
            kAudioUnitProperty_Latency => put(
                data,
                self.unit.latency() as f64 / self.config.lock().output.mSampleRate,
            ),
            kAudioUnitProperty_MaximumFramesPerSlice => put(data, self.config.lock().maximum),
            kAudioUnitProperty_BypassEffect => {
                put(data, self.bypass.load(Ordering::Relaxed) as u32)
            }
            kAudioUnitProperty_SetRenderCallback => {
                put(data, self.inputs[bus as usize].lock().callback)
            }
            kAudioUnitProperty_MakeConnection => {
                put(data, self.inputs[bus as usize].lock().connection)
            }
            kAudioUnitProperty_SupportedNumChannels => ptr::copy_nonoverlapping(
                self.layouts.as_ptr().cast::<u8>(),
                data.cast(),
                length as usize,
            ),
            kAudioUnitProperty_ParameterList => {
                for (i, p) in self.parameters.iter().enumerate() {
                    data.cast::<u32>().add(i).write_unaligned(p.id)
                }
            }
            kAudioUnitProperty_ParameterInfo => {
                let i = self.index(bus).unwrap();
                let p = &self.parameters[i];
                let mut flags = kAudioUnitParameterFlag_IsReadable
                    | kAudioUnitParameterFlag_IsWritable
                    | kAudioUnitParameterFlag_HasCFNameString
                    | kAudioUnitParameterFlag_CFNameRelease;
                if p.non_automatable {
                    flags |= kAudioUnitParameterFlag_NonRealTime
                }
                put(
                    data,
                    AudioUnitParameterInfo {
                        name: p.name,
                        unit: kAudioUnitParameterUnit_Generic,
                        maxValue: 1.,
                        defaultValue: p.default,
                        flags,
                        cfNameString: owned(CFString::new(self.unit.map[i].1.name())).cast(),
                        ..Default::default()
                    },
                );
            }
            _ => return kAudioUnitErr_InvalidProperty,
        }
        0
    }

    fn configure(&self, scope: u32, f: AudioStreamBasicDescription) -> OSStatus {
        let planar = kAudioFormatFlagIsNonInterleaved;
        if !self
            .layouts
            .iter()
            .any(|l| l.inChannels as u32 == f.mChannelsPerFrame)
            || !(f.mSampleRate > 0. && f.mSampleRate <= 1e6)
            || f.mFormatID != kAudioFormatLinearPCM
            || f.mBytesPerFrame != 4
            || f.mBitsPerChannel != 32
            || f.mFramesPerPacket != 1
            || f.mBytesPerPacket != 4
            || f.mFormatFlags & !planar != kAudioFormatFlagsNativeFloatPacked
            || (f.mChannelsPerFrame > 1 && f.mFormatFlags & planar == 0)
        {
            return kAudioUnitErr_FormatNotSupported;
        }
        let mut cfg = self.config.lock();
        let current = if scope == kAudioUnitScope_Input {
            &mut cfg.input
        } else {
            &mut cfg.output
        };
        if self.initialized.load(Ordering::Acquire)
            && (current.mSampleRate != f.mSampleRate
                || current.mChannelsPerFrame != f.mChannelsPerFrame)
        {
            return kAudioUnitErr_Initialized;
        }
        *current = f;
        0
    }

    pub(super) unsafe extern "C" fn set_property(
        &self,
        id: u32,
        scope: u32,
        bus: u32,
        data: *const c_void,
        size: u32,
    ) -> OSStatus {
        match self.property(id, scope, bus) {
            Err(err) => return err,
            Ok((_, false)) => return kAudioUnitErr_PropertyNotWritable,
            Ok((n, _)) if data.is_null() || n != size => return kAudio_ParamError,
            _ => {}
        }
        match id {
            kAudioUnitProperty_PresentPreset => {
                let p = data.cast::<AUPreset>().read_unaligned();
                if p.presetNumber >= 0
                    || p.presetName.is_null()
                    || CFGetTypeID(p.presetName.cast()) != CFStringGetTypeID()
                {
                    return kAudioUnitErr_InvalidPropertyValue;
                }
                self.config.lock().preset = CFString::wrap_under_get_rule(p.presetName.cast());
            }
            kAudioUnitProperty_ClassInfo => {
                if !self.restore_state(data.cast::<*const c_void>().read_unaligned()) {
                    return kAudioUnitErr_InvalidPropertyValue;
                }
            }
            kAudioUnitProperty_SampleRate | kAudioUnitProperty_StreamFormat => {
                let format = if id == kAudioUnitProperty_SampleRate {
                    let cfg = self.config.lock();
                    let mut f = if scope == kAudioUnitScope_Input {
                        cfg.input
                    } else {
                        cfg.output
                    };
                    f.mSampleRate = data.cast::<f64>().read_unaligned();
                    f
                } else {
                    data.cast::<AudioStreamBasicDescription>().read_unaligned()
                };
                let err = self.configure(scope, format);
                if err != 0 {
                    return err;
                }
            }
            kAudioUnitProperty_MaximumFramesPerSlice => {
                let mut cfg = self.config.lock();
                if self.initialized.load(Ordering::Acquire) {
                    return kAudioUnitErr_Initialized;
                }
                let n = data.cast::<u32>().read_unaligned();
                if !(1..=1 << 20).contains(&n) {
                    return kAudioUnitErr_InvalidPropertyValue;
                }
                cfg.maximum = n;
            }
            kAudioUnitProperty_BypassEffect => self
                .bypass
                .store(data.cast::<u32>().read_unaligned() != 0, Ordering::Relaxed),
            kAudioUnitProperty_SetRenderCallback => {
                *self.inputs[bus as usize].lock() = Input {
                    callback: data.cast::<AURenderCallbackStruct>().read_unaligned(),
                    ..Default::default()
                };
            }
            kAudioUnitProperty_MakeConnection => {
                let link = data.cast::<AudioUnitConnection>().read_unaligned();
                let Some(input) = self.inputs.get(link.destInputNumber as usize) else {
                    return kAudio_ParamError;
                };
                if !link.sourceAudioUnit.is_null() {
                    if link.sourceAudioUnit == self.instance {
                        return kAudio_ParamError;
                    }
                    let mut f = AudioStreamBasicDescription::default();
                    let mut length = size_of::<AudioStreamBasicDescription>() as u32;
                    let err = AudioUnitGetProperty(
                        link.sourceAudioUnit,
                        kAudioUnitProperty_StreamFormat,
                        kAudioUnitScope_Output,
                        link.sourceOutputNumber,
                        ptr::addr_of_mut!(f).cast(),
                        &mut length,
                    );
                    if err != 0 {
                        return err;
                    }
                    let err = self.configure(kAudioUnitScope_Input, f);
                    if err != 0 {
                        return err;
                    }
                }
                *input.lock() = Input {
                    connection: link,
                    ..Default::default()
                };
            }
            _ => return kAudioUnitErr_InvalidProperty,
        }
        let listeners = self.listeners.lock().clone();
        for l in listeners {
            if l.id == id {
                if let Some(callback) = l.callback {
                    callback(l.context, self.instance, id, scope, bus)
                }
            }
        }
        0
    }
}
