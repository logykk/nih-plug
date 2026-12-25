//! macOS Audio Unit v2 effects.

mod component;
#[doc(hidden)]
pub mod factory_class;
mod gui;
use crate::wrapper::util::buffer_management::{BufferManager, ChannelPointers};
use crate::{
    event_loop::{EventLoop, MainThreadExecutor, OsEventLoop},
    prelude::*,
    wrapper::{state, util},
};
use parking_lot::Mutex;
use std::{
    ffi::{c_char, c_void},
    sync::{
        atomic::{AtomicBool, AtomicPtr, AtomicU32, Ordering},
        Arc, OnceLock,
    },
};

/// Export one AUv2 effect per library. The bundler reads the registration data
/// from a Mach-O section without loading or executing the plugin.
#[macro_export]
macro_rules! nih_export_au {
    ($plugin:ty) => {
        #[used]
        #[link_section = "__DATA,__nih_au"]
        static NIH_AU_METADATA: [u8; 512] = $crate::wrapper::au::metadata::<$plugin>();

        const _: () = {
            use $crate::wrapper::au::factory_class::*;
            static NAME: [u8; 34] = name::<$plugin>();
            static META_INFO: Info = Info::new(&NAME, true);
            static INFO: Info = Info::new(&NAME, false);
            #[link_section = "__DATA,__objc_data"]
            static mut META: Record = Record::new(&META_INFO, ::std::ptr::null_mut());
            #[link_section = "__DATA,__objc_data"]
            static mut CLASS: Record = Record::new(&INFO, ::std::ptr::addr_of_mut!(META));
            #[used]
            // xtask activates this class list only in the .component copy.
            #[link_section = "__DATA,__nih_au_classes,regular,no_dead_strip"]
            static ENTRY: ClassRef = ClassRef(::std::ptr::addr_of_mut!(CLASS));
            #[used]
            #[link_section = "__DATA,__objc_imageinfo,regular,no_dead_strip"]
            static IMAGE: [u32; 2] = [0, 64];
        };
        #[no_mangle]
        pub unsafe extern "C" fn NIHPlugAUFactory(
            desc: *const ::std::ffi::c_void,
        ) -> *mut ::std::ffi::c_void {
            $crate::wrapper::au::factory::<$plugin>(desc)
        }
    };
}

#[doc(hidden)]
pub const fn metadata<P: AuPlugin>() -> [u8; 512] {
    let mut out = [0; 512];
    let fields: [&[u8]; 6] = [
        &P::AU_MANUFACTURER,
        &P::AU_SUBTYPE,
        P::VERSION.as_bytes(),
        P::VENDOR.as_bytes(),
        P::NAME.as_bytes(),
        match P::MIDI_INPUT {
            MidiConfig::None => b"aufx",
            _ => b"aumf",
        },
    ];
    let mut offset = 0;
    let mut i = 0;
    while i < fields.len() {
        let mut j = 0;
        while j < fields[i].len() {
            assert!(fields[i][j] != 0 && offset < 511);
            out[offset] = fields[i][j];
            offset += 1;
            j += 1;
        }
        offset += 1;
        i += 1;
    }
    out
}

enum Task<P: Plugin> {
    Plugin(P::BackgroundTask),
    Refresh,
}
struct Executor<P: Plugin> {
    task: Mutex<TaskExecutor<P>>,
    editor: OnceLock<Mutex<Box<dyn Editor>>>,
    refresh_pending: AtomicBool,
    view: AtomicPtr<objc::runtime::Object>,
}
impl<P: Plugin> MainThreadExecutor<Task<P>> for Executor<P> {
    fn execute(&self, task: Task<P>, _: bool) {
        match task {
            Task::Plugin(t) => (self.task.lock())(t),
            Task::Refresh => {
                self.refresh_pending.store(false, Ordering::Release);
                if !self.view.load(Ordering::Acquire).is_null() {
                    if let Some(editor) = self.editor.get().and_then(|e| e.try_lock()) {
                        editor.param_values_changed();
                    }
                }
            }
        }
    }
}
type Events<P> = Arc<OsEventLoop<Task<P>, Executor<P>>>;

struct Context<P: Plugin> {
    transport: Transport,
    midi: std::collections::VecDeque<PluginNoteEvent<P>>,
    latency: Arc<AtomicU32>,
    executor: Arc<Executor<P>>,
    events: Events<P>,
}

impl<P: Plugin> InitContext<P> for Context<P> {
    fn plugin_api(&self) -> PluginApi {
        PluginApi::Au
    }
    fn execute(&self, t: P::BackgroundTask) {
        self.executor.execute(Task::Plugin(t), true)
    }
    fn set_latency_samples(&self, n: u32) {
        self.latency.store(n, Ordering::Relaxed)
    }
    fn set_current_voice_capacity(&self, _: u32) {}
}
impl<P: Plugin> ProcessContext<P> for Context<P> {
    fn plugin_api(&self) -> PluginApi {
        PluginApi::Au
    }
    fn execute_background(&self, t: P::BackgroundTask) {
        let _ = self.events.schedule_background(Task::Plugin(t));
    }
    fn execute_gui(&self, t: P::BackgroundTask) {
        let _ = self.events.schedule_gui(Task::Plugin(t));
    }
    fn transport(&self) -> &Transport {
        &self.transport
    }
    fn next_event(&mut self) -> Option<PluginNoteEvent<P>> {
        self.midi.pop_front()
    }
    fn send_event(&mut self, _: PluginNoteEvent<P>) {}
    fn set_latency_samples(&self, n: u32) {
        self.latency.store(n, Ordering::Relaxed)
    }
    fn set_current_voice_capacity(&self, _: u32) {}
}

struct MidiEvent {
    offset: u32,
    bytes: [u8; 3],
}

struct Engine<P: Plugin> {
    plugin: P,
    context: Context<P>,
    buffers: Option<(BufferManager, AudioIOLayout)>,
    config: Option<BufferConfig>,
}
struct Unit<P: Plugin> {
    executor: Arc<Executor<P>>,
    events: Events<P>,
    instance: AtomicPtr<coreaudio_sys::ComponentInstanceRecord>,
    engine: Mutex<Engine<P>>,
    latency: Arc<AtomicU32>,
    params: Arc<dyn Params>,
    map: Vec<(String, ParamPtr, String)>,
    tail: AtomicU32,
    rate: AtomicF32,
}

impl<P: Plugin> Unit<P> {
    fn initialize(&self, rate: f32, max: u32, channels: u32) -> bool {
        let mut engine = self.engine.lock();
        let Engine {
            plugin,
            context,
            buffers,
            config,
        } = &mut *engine;
        let Some((_, layout)) = layouts(P::AUDIO_IO_LAYOUTS).find(|(width, _)| *width == channels)
        else {
            return false;
        };
        let cfg = BufferConfig {
            sample_rate: rate,
            min_buffer_size: None,
            max_buffer_size: max,
            process_mode: ProcessMode::Realtime,
        };
        self.rate.store(rate, Ordering::Relaxed);
        for (_, p, _) in &self.map {
            unsafe { p.update_smoother(rate, true) }
        }
        context.transport = Transport::new(rate);
        if !plugin.initialize(layout, &cfg, context) {
            return false;
        }
        *buffers = Some((
            BufferManager::for_audio_io_layout(max as usize, *layout),
            *layout,
        ));
        plugin.reset();
        *config = Some(cfg);
        true
    }
    fn deactivate(&self) {
        let mut engine = self.engine.lock();
        if engine.config.take().is_some() {
            engine.plugin.deactivate()
        }
    }
    fn reset(&self) {
        self.engine.lock().plugin.reset()
    }
    unsafe fn process(&self, data: *const *mut f32, n: u32, time: i64, midi: &[MidiEvent]) -> bool {
        let Some(mut engine) = self.engine.try_lock() else {
            return false;
        };
        let Engine {
            plugin,
            context,
            buffers,
            ..
        } = &mut *engine;
        context.transport.pos_samples = Some(time);
        context.midi.clear();
        for event in midi {
            if let Ok(note) = NoteEvent::from_midi(event.offset, &event.bytes) {
                context.midi.push_back(note);
            }
        }
        let Some((manager, layout)) = buffers else {
            return false;
        };
        let width = layout.main_output_channels.unwrap().get() as usize;
        // The native scratch array holds main I/O, then sidechains, then extra outputs.
        let port = |index: usize| {
            Some(ChannelPointers {
                ptrs: std::ptr::NonNull::new_unchecked(data.add(index * width).cast_mut()),
                num_channels: width,
            })
        };
        let block = manager.create_buffers(0, n as usize, |source| {
            *source.main_input_channel_pointers = port(0);
            *source.main_output_channel_pointers = port(0);
            for (i, dest) in source
                .aux_input_channel_pointers
                .iter_mut()
                .chain(source.aux_output_channel_pointers.iter_mut())
                .enumerate()
            {
                *dest = port(1 + i);
            }
        });
        let status = util::process_wrapper(|| {
            plugin.process(
                block.main_buffer,
                &mut AuxiliaryBuffers {
                    inputs: block.aux_inputs,
                    outputs: block.aux_outputs,
                },
                context,
            )
        });
        self.tail.store(
            match status {
                ProcessStatus::Tail(n) => n,
                ProcessStatus::KeepAlive => u32::MAX,
                _ => 0,
            },
            Ordering::Relaxed,
        );
        !matches!(status, ProcessStatus::Error(_))
    }
    fn tail(&self) -> u32 {
        self.tail.load(Ordering::Relaxed)
    }
    fn latency(&self) -> u32 {
        self.latency.load(Ordering::Relaxed)
    }
    unsafe fn get(&self, i: usize) -> f32 {
        self.map[i].1.unmodulated_normalized_value()
    }
    unsafe fn set(&self, i: usize, value: f32) {
        let p = self.map[i].1;
        if p.set_normalized_value(value.clamp(0., 1.)) {
            p.update_smoother(self.rate.load(Ordering::Relaxed), false);
            self.refresh_editor();
        }
    }
    fn refresh_editor(&self) {
        if !self.executor.view.load(Ordering::Acquire).is_null()
            && !self.executor.refresh_pending.swap(true, Ordering::AcqRel)
            && !self.events.schedule_gui(Task::Refresh)
        {
            self.executor
                .refresh_pending
                .store(false, Ordering::Release);
        }
    }
    unsafe fn save(&self) -> Option<Vec<u8>> {
        state::serialize_json::<P>(
            self.params.clone(),
            self.map.iter().map(|(id, p, _)| (id, *p)),
        )
        .ok()
    }
    unsafe fn load(&self, bytes: &[u8]) -> bool {
        let Some(state) = state::deserialize_json(bytes) else {
            return false;
        };
        self.restore(state)
    }
    unsafe fn restore(&self, mut state: PluginState) -> bool {
        let mut engine = self.engine.lock();
        if !state::deserialize_object::<P>(
            &mut state,
            self.params.clone(),
            |id| self.map.iter().find(|(s, _, _)| s == id).map(|x| x.1),
            engine.config.as_ref(),
        ) {
            return false;
        }
        let Engine {
            config,
            plugin,
            buffers,
            context,
        } = &mut *engine;
        if let Some(cfg) = config {
            let Some((_, layout)) = buffers else {
                return false;
            };
            if !plugin.initialize(layout, cfg, context) {
                return false;
            }
            plugin.reset();
        }
        drop(engine);
        self.refresh_editor();
        true
    }
}

fn supported(l: &AudioIOLayout) -> Option<u32> {
    if l.main_input_channels != l.main_output_channels
        || l.aux_input_ports
            .iter()
            .chain(l.aux_output_ports)
            .any(|&width| Some(width) != l.main_output_channels)
    {
        return None;
    }
    Some(l.main_output_channels?.get()).filter(|&n| n <= i16::MAX as u32)
}

// AU advertises a fixed bus count. Use the same filtered layouts when
// negotiating channels and initializing DSP so the pointer array in process()
// always has one entry per channel for every advertised bus.
fn layouts(available: &[AudioIOLayout]) -> impl Iterator<Item = (u32, &AudioIOLayout)> {
    let mut topology = None;
    available.iter().filter_map(move |layout| {
        let width = supported(layout)?;
        let buses = (layout.aux_input_ports.len(), layout.aux_output_ports.len());
        (*topology.get_or_insert(buses) == buses).then_some((width, layout))
    })
}

struct Parameter {
    id: u32,
    name: [c_char; 52],
    default: f32,
    non_automatable: bool,
}

#[doc(hidden)]
/// # Safety
/// Called by AudioComponent with a valid component description.
pub unsafe fn factory<P: AuPlugin>(desc: *const c_void) -> *mut c_void {
    if desc.is_null() {
        return std::ptr::null_mut();
    }
    let mut supported_layouts = layouts(P::AUDIO_IO_LAYOUTS).peekable();
    let Some(&(_, first)) = supported_layouts.peek() else {
        return std::ptr::null_mut();
    };
    let inputs = first.aux_input_ports.len();
    let outputs = first.aux_output_ports.len();
    let channels = supported_layouts.map(|(width, _)| width).collect();
    let mut plugin = P::default();
    let params = plugin.params();
    // Keep hidden parameters for state recall, after the host-visible indices.
    let mut map = params.param_map();
    map.sort_by_key(|(_, p, _)| p.flags().contains(ParamFlags::HIDDEN));
    let parameters: Vec<_> = map
        .iter()
        .take_while(|(_, p, _)| !p.flags().contains(ParamFlags::HIDDEN))
        .map(|(id, p, _)| {
            let mut name = [0; 52];
            util::strlcpy(&mut name, p.name());
            Parameter {
                id: util::hash_param_id(id),
                name,
                default: p.default_normalized_value(),
                non_automatable: p.flags().contains(ParamFlags::NON_AUTOMATABLE),
            }
        })
        .collect();
    let executor = Arc::new(Executor::<P> {
        task: Mutex::new(plugin.task_executor()),
        editor: OnceLock::new(),
        refresh_pending: AtomicBool::new(false),
        view: AtomicPtr::default(),
    });
    let events: Events<P> = Arc::new(OsEventLoop::new_and_spawn(Arc::downgrade(&executor)));
    let background = Arc::downgrade(&events);
    let gui = background.clone();
    if let Some(editor) = plugin.editor(AsyncExecutor {
        execute_background: Arc::new(move |task| {
            if let Some(events) = background.upgrade() {
                let _ = events.schedule_background(Task::Plugin(task));
            }
        }),
        execute_gui: Arc::new(move |task| {
            if let Some(events) = gui.upgrade() {
                let _ = events.schedule_gui(Task::Plugin(task));
            }
        }),
    }) {
        let _ = executor.editor.set(Mutex::new(editor));
    }
    let latency = Arc::new(AtomicU32::new(0));
    let context = Context {
        transport: Transport::new(44100.),
        midi: std::collections::VecDeque::with_capacity(4096),
        latency: latency.clone(),
        events: events.clone(),
        executor: executor.clone(),
    };
    let unit = Unit {
        executor,
        events,
        instance: AtomicPtr::default(),
        engine: Mutex::new(Engine {
            plugin,
            context,
            buffers: None,
            config: None,
        }),
        latency,
        params,
        map,
        tail: AtomicU32::new(0),
        rate: AtomicF32::new(44100.),
    };
    component::Component::create(
        *desc.cast(),
        unit,
        channels,
        inputs + 1,
        outputs + 1,
        parameters,
    )
}
