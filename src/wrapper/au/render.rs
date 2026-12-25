use super::*;

const CAPACITY: usize = 4096;
struct Change {
    offset: u32,
    index: usize,
    value: f32,
}

pub(super) struct Events {
    changes: Vec<Change>,
    midi: Vec<MidiEvent>,
}
impl Default for Events {
    fn default() -> Self {
        Self {
            changes: Vec::with_capacity(CAPACITY),
            midi: Vec::with_capacity(CAPACITY),
        }
    }
}
impl Events {
    pub(super) fn clear(&mut self) {
        self.changes.clear();
        self.midi.clear();
    }
    pub(super) fn queue(&mut self, offset: u32, index: usize, value: f32) -> OSStatus {
        if self.changes.len() == CAPACITY {
            return kAudioUnitErr_CannotDoInCurrentContext;
        }
        let pos = self.changes.partition_point(|c| c.offset <= offset);
        self.changes.insert(
            pos,
            Change {
                offset,
                index,
                value,
            },
        );
        0
    }
}

pub(super) struct Renderer {
    width: usize,
    maximum: u32,
    scratch: Vec<f32>,
    channels: Vec<*mut f32>,
    // AudioBufferList has a variable-length trailing array. u64 storage
    // provides the alignment required by AudioBuffer on macOS.
    list: Vec<u64>,
    pub(super) last: Option<(f64, u32)>,
}
impl Renderer {
    pub(super) fn new(width: usize, ports: usize, maximum: u32) -> Self {
        let bytes = size_of::<AudioBufferList>() + (width - 1) * size_of::<AudioBuffer>();
        Self {
            width,
            maximum,
            scratch: vec![0.; width * ports * maximum as usize],
            channels: vec![ptr::null_mut(); width * ports],
            list: vec![0; bytes.div_ceil(8)],
            last: None,
        }
    }

    unsafe fn pull<P: AuPlugin>(
        &mut self,
        c: &Component<P>,
        flags: u32,
        time: *const AudioTimeStamp,
        frames: u32,
    ) -> OSStatus {
        let list = self.list.as_mut_ptr().cast::<AudioBufferList>();
        let buffers = ptr::addr_of_mut!((*list).mBuffers).cast::<AudioBuffer>();
        let bytes = frames * 4;
        for (bus, input) in c.inputs.iter().enumerate() {
            let Some(input) = input.try_lock().map(|i| *i) else {
                return kAudioUnitErr_CannotDoInCurrentContext;
            };
            (*list).mNumberBuffers = self.width as u32;
            let base = self
                .scratch
                .as_mut_ptr()
                .add(bus * self.width * self.maximum as usize);
            for i in 0..self.width {
                buffers.add(i).write(AudioBuffer {
                    mNumberChannels: 1,
                    mDataByteSize: bytes,
                    mData: base.add(i * self.maximum as usize).cast(),
                });
            }
            let link = input.connection;
            let mut action = flags;
            let result = if !link.sourceAudioUnit.is_null() {
                AudioUnitRender(
                    link.sourceAudioUnit,
                    &mut action,
                    time,
                    link.sourceOutputNumber,
                    frames,
                    list,
                )
            } else if let Some(callback) = input.callback.inputProc {
                callback(
                    input.callback.inputProcRefCon,
                    &mut action,
                    time,
                    bus as u32,
                    frames,
                    list,
                )
            } else if bus == 0 {
                return kAudioUnitErr_NoConnection;
            } else {
                action |= kAudioUnitRenderAction_OutputIsSilence;
                0
            };
            if result != 0 {
                return result;
            }
            if (*list).mNumberBuffers as usize != self.width {
                return kAudio_ParamError;
            }
            for i in 0..self.width {
                let src = *buffers.add(i);
                let dst = base.add(i * self.maximum as usize);
                if action & kAudioUnitRenderAction_OutputIsSilence != 0 {
                    ptr::write_bytes(dst, 0, frames as usize);
                } else if src.mData.is_null() || src.mDataByteSize < bytes {
                    return kAudio_ParamError;
                } else if src.mData != dst.cast() {
                    ptr::copy(src.mData.cast::<f32>(), dst, frames as usize);
                }
            }
        }
        0
    }

    unsafe fn process<P: AuPlugin>(
        &mut self,
        c: &Component<P>,
        events: &mut Events,
        time: i64,
        frames: u32,
    ) -> OSStatus {
        let bypass = c.bypass.load(Ordering::Relaxed);
        if bypass {
            self.scratch[c.inputs.len() * self.width * self.maximum as usize..].fill(0.);
        }
        let mut start = 0;
        let mut midi = events.midi.as_mut_slice();
        // Split at immediate automation events. MIDI offsets are relative to each sub-block.
        for change in events.changes.iter().map(Some).chain(std::iter::once(None)) {
            let end = change.map_or(frames, |v| v.offset.min(frames));
            if !bypass && end > start {
                for (i, p) in self.channels.iter_mut().enumerate() {
                    *p = self
                        .scratch
                        .as_mut_ptr()
                        .add(i * self.maximum as usize + start as usize);
                }
                let count = midi.partition_point(|e| e.offset < end);
                let (current, rest) = midi.split_at_mut(count);
                for e in current.iter_mut() {
                    e.offset -= start;
                }
                if !c.unit.process(
                    self.channels.as_ptr(),
                    end - start,
                    time.saturating_add(start as i64),
                    current,
                ) {
                    return kAudioUnitErr_CannotDoInCurrentContext;
                }
                midi = rest;
                start = end;
            }
            if let Some(change) = change {
                c.unit.set(change.index, change.value)
            }
        }
        0
    }
}

impl<P: AuPlugin> Component<P> {
    pub(super) unsafe extern "C" fn schedule(
        &self,
        events: *const AudioUnitParameterEvent,
        count: u32,
    ) -> OSStatus {
        if !self.initialized.load(Ordering::Acquire) {
            return kAudioUnitErr_Uninitialized;
        }
        if events.is_null() && count != 0 {
            return kAudio_ParamError;
        }
        let Some(mut queue) = self.events.try_lock() else {
            return kAudioUnitErr_CannotDoInCurrentContext;
        };
        for i in 0..count as usize {
            let e = &*events.add(i);
            if e.scope != 0 || e.element != 0 || e.eventType != kParameterEvent_Immediate {
                return kAudioUnitErr_InvalidParameter;
            }
            let Some(index) = self.index(e.parameter) else {
                return kAudioUnitErr_InvalidParameter;
            };
            let value = e.eventValues.immediate;
            if !value.value.is_finite() {
                return kAudioUnitErr_InvalidParameter;
            }
            let result = queue.queue(value.bufferOffset, index, value.value);
            if result != 0 {
                return result;
            }
        }
        0
    }

    pub(super) extern "C" fn midi(&self, status: u32, a: u32, b: u32, offset: u32) -> OSStatus {
        if !self.initialized.load(Ordering::Acquire) {
            return kAudioUnitErr_Uninitialized;
        }
        let Some(mut queue) = self.events.try_lock() else {
            return kAudioUnitErr_CannotDoInCurrentContext;
        };
        if queue.midi.len() == CAPACITY {
            return kAudioUnitErr_CannotDoInCurrentContext;
        }
        let pos = queue.midi.partition_point(|e| e.offset <= offset);
        queue.midi.insert(
            pos,
            MidiEvent {
                offset,
                bytes: [status as u8, a as u8, b as u8],
            },
        );
        0
    }

    pub(super) unsafe extern "C" fn render(
        &self,
        flags: *mut u32,
        time: *const AudioTimeStamp,
        bus: u32,
        frames: u32,
        out: *mut AudioBufferList,
    ) -> OSStatus {
        let Some(mut guard) = self.renderer.try_lock() else {
            return kAudioUnitErr_CannotDoInCurrentContext;
        };
        let Some(r) = guard.as_mut() else {
            return kAudioUnitErr_Uninitialized;
        };
        if bus as usize >= self.outputs {
            return kAudioUnitErr_InvalidElement;
        }
        if frames > r.maximum {
            return kAudioUnitErr_TooManyFramesToProcess;
        }
        if flags.is_null()
            || time.is_null()
            || out.is_null()
            || (*out).mNumberBuffers as usize != r.width
        {
            return kAudio_ParamError;
        }
        if frames == 0 {
            return 0;
        }
        let Some(callbacks) = self.notifications.try_lock().map(|v| Arc::clone(&v)) else {
            return kAudioUnitErr_CannotDoInCurrentContext;
        };
        let notify = move |action: u32| {
            for cb in callbacks.iter() {
                if let Some(f) = cb.inputProc {
                    f(
                        cb.inputProcRefCon,
                        &mut (*flags | action),
                        time,
                        bus,
                        frames,
                        out,
                    );
                }
            }
        };
        notify(kAudioUnitRenderAction_PreRender);
        // Hosts pull buses individually. Reuse one DSP pass for the same timestamp.
        let stamp = ((*time).mSampleTime, frames);
        if self.outputs == 1 || r.last != Some(stamp) {
            r.last = None;
            let mut result = r.pull(self, *flags, time, frames);
            let Some(mut events) = self.events.try_lock() else {
                return kAudioUnitErr_CannotDoInCurrentContext;
            };
            if result == 0 {
                result = r.process(self, &mut events, stamp.0 as i64, frames);
            }
            events.clear();
            if result != 0 {
                return result;
            }
            r.last = Some(stamp);
        }
        *flags &= !kAudioUnitRenderAction_OutputIsSilence;
        let port = if bus == 0 {
            0
        } else {
            self.inputs.len() + bus as usize - 1
        };
        let buffers = ptr::addr_of_mut!((*out).mBuffers).cast::<AudioBuffer>();
        for i in 0..r.width {
            let dst = &mut *buffers.add(i);
            let src = r
                .scratch
                .as_mut_ptr()
                .add((port * r.width + i) * r.maximum as usize);
            if dst.mData.is_null() {
                dst.mData = src.cast();
            } else if dst.mDataByteSize < frames * 4 {
                return kAudio_ParamError;
            } else if dst.mData != src.cast() {
                ptr::copy(src, dst.mData.cast(), frames as usize);
            }
            dst.mDataByteSize = frames * 4;
            dst.mNumberChannels = 1;
        }
        notify(kAudioUnitRenderAction_PostRender);
        0
    }
}
