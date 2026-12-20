use crate::config::DspSettings;
use crate::dsp::{FRAME_SAMPLES, SAMPLE_RATE, TelemetrySnapshot, VoipLagEngine};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{SampleFormat, Stream, StreamConfig};
use crossbeam_channel::{Receiver, Sender};
use rtrb::{Consumer, Producer, RingBuffer};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle, Thread};
use std::time::Duration;

const RING_SECONDS: usize = 1;

#[derive(Debug, Clone)]
pub struct AudioDeviceInfo {
    pub name: String,
    pub is_default: bool,
    pub is_vb_cable: bool,
    pub is_virtual: bool,
}

#[derive(Debug, Clone, Default)]
pub struct DeviceInventory {
    pub inputs: Vec<AudioDeviceInfo>,
    pub outputs: Vec<AudioDeviceInfo>,
    pub vb_cable_output: Option<String>,
}

impl DeviceInventory {
    pub fn scan() -> Self {
        let host = cpal::default_host();
        let default_in = host
            .default_input_device()
            .and_then(|d| d.description().ok())
            .map(|d| d.name().to_owned());
        let default_out = host
            .default_output_device()
            .and_then(|d| d.description().ok())
            .map(|d| d.name().to_owned());

        let mut inputs = Vec::new();
        if let Ok(devs) = host.input_devices() {
            for dev in devs {
                if let Ok(desc) = dev.description() {
                    let name = desc.name().to_owned();
                    let is_vb_cable = is_vb_cable_name(&name);
                    let is_virtual = is_vb_cable || is_virtual_device_name(&name);
                    if !inputs.iter().any(|i: &AudioDeviceInfo| i.name == name) {
                        inputs.push(AudioDeviceInfo {
                            is_default: default_in.as_deref() == Some(name.as_str()),
                            is_vb_cable,
                            is_virtual,
                            name,
                        });
                    }
                }
            }
        }

        let mut outputs = Vec::new();
        let mut vb_cable_output = None;
        if let Ok(devs) = host.output_devices() {
            for dev in devs {
                if let Ok(desc) = dev.description() {
                    let name = desc.name().to_owned();
                    let is_vb_cable = is_vb_cable_input_endpoint(&name);
                    let is_virtual = is_vb_cable || is_virtual_device_name(&name);
                    if is_vb_cable && vb_cable_output.is_none() {
                        vb_cable_output = Some(name.clone());
                    }
                    if !outputs.iter().any(|o: &AudioDeviceInfo| o.name == name) {
                        outputs.push(AudioDeviceInfo {
                            is_default: default_out.as_deref() == Some(name.as_str()),
                            is_vb_cable,
                            is_virtual,
                            name,
                        });
                    }
                }
            }
        }

        Self {
            inputs,
            outputs,
            vb_cable_output,
        }
    }
}

pub fn is_vb_cable_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.contains("vb-audio") || lower.contains("cable input") || lower.contains("cable output")
}

pub fn is_vb_cable_input_endpoint(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.contains("cable input") || (lower.contains("vb-audio") && lower.contains("input"))
}

fn is_virtual_device_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.contains("virtual")
        || lower.contains("droidcam")
        || lower.contains("voicemeeter")
        || lower.contains("steam streaming")
        || lower.contains("oculus")
}

#[derive(Debug, Clone)]
pub struct RoutingSpec {
    pub input_device: Option<String>,
    pub output_device: Option<String>,
    pub monitor_device: Option<String>,
    pub live_monitor: bool,
}

#[derive(Debug, Clone, Copy)]
struct SharedParams {
    enabled: bool,
    dsp: DspSettings,
    live_monitor: bool,
}

#[derive(Debug, Clone, Default)]
pub struct AudioStatus {
    pub running: bool,
    pub active_output: Option<String>,
    pub active_monitor: Option<String>,
    pub error: Option<String>,
}

struct LinearResampler {
    ratio: f64, // input samples per output sample
    pos: f64,   // fractional position in current input chunk; may sit in (-1.0, 0.0) using `prev`
    prev: f32,
}

impl LinearResampler {
    fn new(in_rate: u32, out_rate: u32) -> Self {
        Self {
            ratio: in_rate.max(8000) as f64 / out_rate.max(8000) as f64,
            pos: 0.0,
            prev: 0.0,
        }
    }

    fn process(&mut self, input: &[f32], out: &mut Vec<f32>) {
        if input.is_empty() {
            return;
        }
        if (self.ratio - 1.0).abs() < 1e-6 {
            out.extend_from_slice(input);
            self.prev = *input.last().unwrap_or(&self.prev);
            return;
        }
        let n = input.len();
        let limit = (n - 1) as f64;

        while self.pos < limit {
            let (s0, s1, frac) = if self.pos < 0.0 {
                (self.prev, input[0], (self.pos + 1.0) as f32)
            } else {
                let idx = self.pos as usize;
                let frac = (self.pos - idx as f64) as f32;
                (input[idx], input[(idx + 1).min(n - 1)], frac)
            };
            out.push(s0 + (s1 - s0) * frac);
            self.pos += self.ratio;
        }

        // Preserve fractional phase relative to the next chunk (prev sits at virtual index -1)
        self.pos -= n as f64;
        self.prev = input[n - 1];
    }
}

type MonitorRoute = Option<(Producer<f32>, u32)>;

struct ActivePipeline {
    stop_flag: Arc<AtomicBool>,
    worker_thread: Thread,
    monitor_tx: Sender<MonitorRoute>,
    worker: Option<JoinHandle<()>>,
    _in_stream: Stream,
    _out_stream: Option<Stream>,
    mon_stream: Option<Stream>,
}

impl Drop for ActivePipeline {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        self.worker_thread.unpark();
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

pub struct AudioEngine {
    shared_params: Arc<Mutex<SharedParams>>,
    params_gen: Arc<AtomicU64>,
    telemetry: Arc<Mutex<TelemetrySnapshot>>,
    stream_error: Arc<Mutex<Option<String>>>,
    pipeline: Option<ActivePipeline>,
    status: AudioStatus,
}

impl AudioEngine {
    pub fn new(initial_dsp: DspSettings, live_monitor: bool) -> Self {
        Self {
            shared_params: Arc::new(Mutex::new(SharedParams {
                enabled: false,
                dsp: initial_dsp.clamped(),
                live_monitor,
            })),
            params_gen: Arc::new(AtomicU64::new(1)),
            telemetry: Arc::new(Mutex::new(TelemetrySnapshot::default())),
            stream_error: Arc::new(Mutex::new(None)),
            pipeline: None,
            status: AudioStatus::default(),
        }
    }

    pub fn set_enabled(&self, enabled: bool) {
        if let Ok(mut p) = self.shared_params.lock() {
            p.enabled = enabled;
        }
        self.params_gen.fetch_add(1, Ordering::Release);
    }

    pub fn set_dsp(&self, dsp: DspSettings) {
        if let Ok(mut p) = self.shared_params.lock() {
            p.dsp = dsp.clamped();
        }
        self.params_gen.fetch_add(1, Ordering::Release);
    }

    fn set_live_monitor_flag(&self, live_monitor: bool) {
        if let Ok(mut p) = self.shared_params.lock() {
            p.live_monitor = live_monitor;
        }
        self.params_gen.fetch_add(1, Ordering::Release);
    }

    pub fn telemetry(&self) -> TelemetrySnapshot {
        self.telemetry
            .lock()
            .map(|t| *t)
            .unwrap_or_default()
    }

    pub fn runtime_error(&self) -> Option<String> {
        self.stream_error
            .lock()
            .ok()
            .and_then(|e| e.clone())
            .or_else(|| self.status.error.clone())
    }

    pub fn status(&self) -> &AudioStatus {
        &self.status
    }

    pub fn stop(&mut self) {
        self.pipeline = None;
        self.status.running = false;
        self.status.active_monitor = None;
    }

    /// Hot-swaps Live Monitor headphones without interrupting the active mic -> VB-Cable stream.
    pub fn update_monitor(&mut self, live_monitor: bool, monitor_device: Option<&str>) {
        self.set_live_monitor_flag(live_monitor);
        let Some(pipe) = self.pipeline.as_mut() else {
            return;
        };

        // Drop existing monitor stream before opening a new one
        let _ = pipe.monitor_tx.send(None);
        pipe.mon_stream = None;
        self.status.active_monitor = None;

        if !live_monitor {
            if self
                .status
                .error
                .as_deref()
                .is_some_and(|e| e.starts_with("Live Monitor"))
            {
                self.status.error = None;
            }
            return;
        }

        let host = cpal::default_host();
        match open_monitor_stream(
            &host,
            monitor_device,
            self.status.active_output.as_deref(),
            Arc::clone(&self.stream_error),
        ) {
            Ok(Some((mon_name, stream, prod, rate))) => {
                let _ = pipe.monitor_tx.send(Some((prod, rate)));
                pipe.mon_stream = Some(stream);
                self.status.active_monitor = Some(mon_name);
                if self
                    .status
                    .error
                    .as_deref()
                    .is_some_and(|e| e.starts_with("Live Monitor"))
                {
                    self.status.error = None;
                }
            }
            Ok(None) => {
                self.status.error =
                    Some("Live Monitor: no headphones output selected.".to_owned());
            }
            Err(err) => {
                self.status.error = Some(err);
            }
        }
    }

    pub fn reconfigure(&mut self, spec: &RoutingSpec) {
        self.pipeline = None;
        self.set_live_monitor_flag(spec.live_monitor);
        if let Ok(mut e) = self.stream_error.lock() {
            *e = None;
        }

        let host = cpal::default_host();

        let in_device = find_input_device(&host, spec.input_device.as_deref());
        let Some(in_dev) = in_device else {
            self.status = AudioStatus {
                running: false,
                error: Some("No microphone input device found. Plug in a mic and click Refresh.".to_owned()),
                ..Default::default()
            };
            return;
        };
        let in_name = in_dev
            .description()
            .map(|d| d.name().to_owned())
            .unwrap_or_else(|_| "Microphone".to_owned());

        let in_cfg = match in_dev.default_input_config() {
            Ok(c) => c,
            Err(e) => {
                self.status = AudioStatus {
                    running: false,
                    error: Some(format!("Could not read mic config ({in_name}): {e}")),
                    ..Default::default()
                };
                return;
            }
        };
        let in_rate = in_cfg.sample_rate();
        let in_channels = in_cfg.channels() as usize;
        let in_format = in_cfg.sample_format();
        let in_stream_cfg: StreamConfig = in_cfg.into();

        // Primary output (VB-Cable or user-chosen output — never silently falls back to speakers)
        let mut active_output = None;
        let mut out_stream = None;
        let mut primary_out_route: Option<(Producer<f32>, u32)> = None;
        let mut non_fatal_error: Option<String> = None;

        if let Some(wanted_out) = spec.output_device.as_deref()
            && is_vb_cable_name(&in_name)
            && is_vb_cable_name(wanted_out)
        {
            non_fatal_error = Some(
                "Blocked VB-Cable feedback loop: pick your physical microphone as input."
                    .to_owned(),
            );
        } else if let Some(wanted_out) = spec.output_device.as_deref()
            && let Some(out_dev) = find_output_device(&host, Some(wanted_out))
        {
            let out_name = out_dev
                .description()
                .map(|d| d.name().to_owned())
                .unwrap_or_else(|_| "Output".to_owned());
            match out_dev.default_output_config() {
                Ok(out_cfg) => {
                    let out_rate = out_cfg.sample_rate();
                    let out_channels = out_cfg.channels() as usize;
                    let out_format = out_cfg.sample_format();
                    let out_stream_cfg: StreamConfig = out_cfg.into();
                    let (prod, cons) = RingBuffer::<f32>::new((out_rate as usize) * RING_SECONDS);
                    match build_mono_output_stream(
                        &out_dev,
                        out_stream_cfg,
                        out_format,
                        out_channels,
                        cons,
                        Arc::clone(&self.stream_error),
                        "Virtual mic output disconnected — click Refresh.",
                    ) {
                        Ok(stream) => {
                            if let Err(e) = stream.play() {
                                non_fatal_error = Some(format!("Output stream failed to start: {e}"));
                            } else {
                                active_output = Some(out_name);
                                primary_out_route = Some((prod, out_rate));
                                out_stream = Some(stream);
                            }
                        }
                        Err(e) => {
                            non_fatal_error = Some(format!("Could not open virtual output: {e}"));
                        }
                    }
                }
                Err(e) => {
                    non_fatal_error = Some(format!("Could not read output config: {e}"));
                }
            }
        }

        // Optional Live Monitor output (headphones)
        let mut active_monitor = None;
        let mut mon_stream = None;
        let mut monitor_out_route: MonitorRoute = None;

        if spec.live_monitor {
            match open_monitor_stream(
                &host,
                spec.monitor_device.as_deref(),
                active_output.as_deref(),
                Arc::clone(&self.stream_error),
            ) {
                Ok(Some((mon_name, stream, prod, rate))) => {
                    active_monitor = Some(mon_name);
                    monitor_out_route = Some((prod, rate));
                    mon_stream = Some(stream);
                }
                Ok(None) => {
                    non_fatal_error =
                        Some("Live Monitor: select a headphones output device.".to_owned());
                }
                Err(err) => {
                    non_fatal_error = Some(err);
                }
            }
        }

        let (mic_prod, mic_cons) = RingBuffer::<f32>::new((in_rate as usize) * RING_SECONDS);
        let (monitor_tx, monitor_rx) = crossbeam_channel::unbounded::<MonitorRoute>();
        let stop_flag = Arc::new(AtomicBool::new(false));
        let worker_stop = Arc::clone(&stop_flag);
        let worker_params = Arc::clone(&self.shared_params);
        let worker_gen = Arc::clone(&self.params_gen);
        let worker_telemetry = Arc::clone(&self.telemetry);

        let worker = match thread::Builder::new()
            .name("999ms-dsp".to_owned())
            .spawn(move || {
                run_dsp_worker(
                    worker_stop,
                    worker_params,
                    worker_gen,
                    worker_telemetry,
                    mic_cons,
                    in_rate,
                    primary_out_route,
                    monitor_out_route,
                    monitor_rx,
                );
            }) {
            Ok(h) => h,
            Err(e) => {
                self.status = AudioStatus {
                    running: false,
                    error: Some(format!("Failed to start DSP worker thread: {e}")),
                    ..Default::default()
                };
                return;
            }
        };

        let worker_thread = worker.thread().clone();
        let in_stream = match build_mono_input_stream(
            &in_dev,
            in_stream_cfg,
            in_format,
            in_channels,
            mic_prod,
            worker_thread.clone(),
            Arc::clone(&self.stream_error),
        ) {
            Ok(s) => s,
            Err(e) => {
                stop_flag.store(true, Ordering::SeqCst);
                worker_thread.unpark();
                let _ = worker.join();
                self.status = AudioStatus {
                    running: false,
                    error: Some(format!("Failed to open microphone ({in_name}): {e}")),
                    ..Default::default()
                };
                return;
            }
        };

        if let Err(e) = in_stream.play() {
            stop_flag.store(true, Ordering::SeqCst);
            worker_thread.unpark();
            let _ = worker.join();
            self.status = AudioStatus {
                running: false,
                active_output,
                active_monitor,
                error: Some(format!("Failed to start microphone stream ({in_name}): {e}")),
            };
            return;
        }

        self.pipeline = Some(ActivePipeline {
            stop_flag,
            worker_thread,
            monitor_tx,
            worker: Some(worker),
            _in_stream: in_stream,
            _out_stream: out_stream,
            mon_stream,
        });

        self.status = AudioStatus {
            running: true,
            active_output,
            active_monitor,
            error: non_fatal_error,
        };
    }
}

fn open_monitor_stream(
    host: &cpal::Host,
    monitor_device: Option<&str>,
    active_output: Option<&str>,
    stream_error: Arc<Mutex<Option<String>>>,
) -> Result<Option<(String, Stream, Producer<f32>, u32)>, String> {
    if monitor_device.is_some() && monitor_device == active_output {
        return Err(
            "Live Monitor skipped: choose headphones different from Virtual Mic Output."
                .to_owned(),
        );
    }
    let Some(mon_dev) = find_output_device(host, monitor_device) else {
        return Ok(None);
    };
    let mon_name = mon_dev
        .description()
        .map(|d| d.name().to_owned())
        .unwrap_or_else(|_| "Headphones".to_owned());
    if active_output == Some(mon_name.as_str()) {
        return Err(
            "Live Monitor skipped: monitor device matches Virtual Mic Output.".to_owned(),
        );
    }
    let mon_cfg = mon_dev
        .default_output_config()
        .map_err(|e| format!("Live Monitor config error: {e}"))?;
    let mon_rate = mon_cfg.sample_rate();
    let mon_channels = mon_cfg.channels() as usize;
    let mon_format = mon_cfg.sample_format();
    let mon_stream_cfg: StreamConfig = mon_cfg.into();
    let (prod, cons) = RingBuffer::<f32>::new((mon_rate as usize) * RING_SECONDS);
    let stream = build_mono_output_stream(
        &mon_dev,
        mon_stream_cfg,
        mon_format,
        mon_channels,
        cons,
        stream_error,
        "Live Monitor headphones disconnected — click Refresh.",
    )
    .map_err(|e| format!("Live Monitor failed to open: {e}"))?;
    stream
        .play()
        .map_err(|e| format!("Live Monitor failed to start: {e}"))?;
    Ok(Some((mon_name, stream, prod, mon_rate)))
}

#[allow(clippy::too_many_arguments)]
fn run_dsp_worker(
    stop_flag: Arc<AtomicBool>,
    shared_params: Arc<Mutex<SharedParams>>,
    params_gen: Arc<AtomicU64>,
    telemetry_out: Arc<Mutex<TelemetrySnapshot>>,
    mut mic_cons: Consumer<f32>,
    in_rate: u32,
    mut primary_out: Option<(Producer<f32>, u32)>,
    mut monitor_out: MonitorRoute,
    monitor_rx: Receiver<MonitorRoute>,
) {
    let Ok(mut engine) = VoipLagEngine::new(0x3939_396D_735F_564F) else {
        return;
    };

    let mut in_resampler = LinearResampler::new(in_rate, SAMPLE_RATE);
    let mut primary_resampler = primary_out
        .as_ref()
        .map(|(_, rate)| LinearResampler::new(SAMPLE_RATE, *rate));
    let mut monitor_resampler = monitor_out
        .as_ref()
        .map(|(_, rate)| LinearResampler::new(SAMPLE_RATE, *rate));

    let mut raw_chunk = Vec::with_capacity(2048);
    let mut resampled_in = Vec::with_capacity(FRAME_SAMPLES * 6);
    let mut read_cursor = 0usize;
    let mut frame_in = [0.0f32; FRAME_SAMPLES];
    let mut frame_out = [0.0f32; FRAME_SAMPLES];
    let mut primary_buf = Vec::with_capacity(2048);
    let mut monitor_buf = Vec::with_capacity(2048);

    let mut seen_gen = 0u64;
    let mut last_params = SharedParams {
        enabled: false,
        dsp: DspSettings::default(),
        live_monitor: false,
    };

    while !stop_flag.load(Ordering::Relaxed) {
        // Apply any hot-swapped Live Monitor route immediately
        while let Ok(new_mon) = monitor_rx.try_recv() {
            monitor_resampler = new_mon
                .as_ref()
                .map(|(_, rate)| LinearResampler::new(SAMPLE_RATE, *rate));
            monitor_out = new_mon;
        }

        let avail = mic_cons.slots();
        if avail == 0 {
            thread::park_timeout(Duration::from_millis(5));
            continue;
        }

        raw_chunk.clear();
        let to_read = avail.min(2048);
        if let Ok(chunk) = mic_cons.read_chunk(to_read) {
            let (s1, s2) = chunk.as_slices();
            raw_chunk.extend_from_slice(s1);
            raw_chunk.extend_from_slice(s2);
            chunk.commit_all();
        }

        in_resampler.process(&raw_chunk, &mut resampled_in);

        // Guard against unbounded capture accumulation if OS paused the process
        let pending = resampled_in.len().saturating_sub(read_cursor);
        if pending > FRAME_SAMPLES * 6 {
            read_cursor = resampled_in.len() - FRAME_SAMPLES * 2;
        }

        while resampled_in.len() - read_cursor >= FRAME_SAMPLES {
            frame_in.copy_from_slice(&resampled_in[read_cursor..read_cursor + FRAME_SAMPLES]);
            read_cursor += FRAME_SAMPLES;

            let cur_gen = params_gen.load(Ordering::Acquire);
            if cur_gen != seen_gen
                && let Ok(guard) = shared_params.try_lock()
            {
                last_params = *guard;
                seen_gen = cur_gen;
            }

            engine.process_frame(&frame_in, &mut frame_out, last_params.enabled, last_params.dsp);

            if let Ok(mut t) = telemetry_out.try_lock() {
                *t = engine.telemetry();
            }

            if let (Some((prod, out_rate)), Some(resamp)) =
                (primary_out.as_mut(), primary_resampler.as_mut())
            {
                primary_buf.clear();
                resamp.process(&frame_out, &mut primary_buf);
                push_with_drift_guard(prod, &primary_buf, *out_rate);
            }

            if last_params.live_monitor
                && let (Some((prod, mon_rate)), Some(resamp)) =
                    (monitor_out.as_mut(), monitor_resampler.as_mut())
            {
                monitor_buf.clear();
                resamp.process(&frame_out, &mut monitor_buf);
                push_with_drift_guard(prod, &monitor_buf, *mon_rate);
            }
        }

        // Compact read buffer without per-frame memmoves
        if read_cursor >= resampled_in.len() {
            resampled_in.clear();
            read_cursor = 0;
        } else if read_cursor >= FRAME_SAMPLES * 4 {
            let rem = resampled_in.len() - read_cursor;
            resampled_in.copy_within(read_cursor.., 0);
            resampled_in.truncate(rem);
            read_cursor = 0;
        }
    }
}

fn push_with_drift_guard(prod: &mut Producer<f32>, samples: &[f32], out_rate: u32) {
    let max_queued = (out_rate as usize) / 12; // Keep output queue tightly bounded <= ~83 ms
    let capacity = prod.buffer().capacity();
    let queued = capacity.saturating_sub(prod.slots());
    if queued > max_queued {
        return;
    }
    let free = prod.slots().min(samples.len());
    if free > 0
        && let Ok(mut chunk) = prod.write_chunk(free)
    {
        let (s1, s2) = chunk.as_mut_slices();
        let n1 = s1.len().min(free);
        s1[..n1].copy_from_slice(&samples[..n1]);
        let rem = free - n1;
        if rem > 0 {
            s2[..rem].copy_from_slice(&samples[n1..n1 + rem]);
        }
        chunk.commit_all();
    }
}

fn find_input_device(host: &cpal::Host, wanted: Option<&str>) -> Option<cpal::Device> {
    if let Some(name) = wanted
        && let Ok(devs) = host.input_devices()
    {
        for dev in devs {
            if dev.description().is_ok_and(|d| d.name() == name) {
                return Some(dev);
            }
        }
    }
    host.default_input_device()
}

fn find_output_device(host: &cpal::Host, wanted: Option<&str>) -> Option<cpal::Device> {
    if let Some(name) = wanted
        && let Ok(devs) = host.output_devices()
    {
        for dev in devs {
            if dev.description().is_ok_and(|d| d.name() == name) {
                return Some(dev);
            }
        }
    }
    if wanted.is_some() {
        return None;
    }
    host.default_output_device()
}

fn build_mono_input_stream(
    dev: &cpal::Device,
    cfg: StreamConfig,
    format: SampleFormat,
    channels: usize,
    mut prod: Producer<f32>,
    worker_thread: Thread,
    stream_error: Arc<Mutex<Option<String>>>,
) -> Result<Stream, cpal::Error> {
    let err_fn = move |err: cpal::Error| {
        if let Ok(mut slot) = stream_error.try_lock()
            && slot.is_none()
        {
            *slot = Some(format!("Microphone stream lost ({err}) — click Refresh."));
        }
    };
    let ch = channels.max(1);
    match format {
        SampleFormat::F32 => dev.build_input_stream(
            cfg,
            move |data: &[f32], _| {
                if push_mono_f32(&mut prod, data, ch) {
                    worker_thread.unpark();
                }
            },
            err_fn,
            None,
        ),
        SampleFormat::I16 => dev.build_input_stream(
            cfg,
            move |data: &[i16], _| {
                if push_mono_i16(&mut prod, data, ch) {
                    worker_thread.unpark();
                }
            },
            err_fn,
            None,
        ),
        SampleFormat::U16 => dev.build_input_stream(
            cfg,
            move |data: &[u16], _| {
                if push_mono_u16(&mut prod, data, ch) {
                    worker_thread.unpark();
                }
            },
            err_fn,
            None,
        ),
        _ => dev.build_input_stream(
            cfg,
            move |data: &[f32], _| {
                if push_mono_f32(&mut prod, data, ch) {
                    worker_thread.unpark();
                }
            },
            err_fn,
            None,
        ),
    }
}

fn push_mono_f32(prod: &mut Producer<f32>, data: &[f32], ch: usize) -> bool {
    let frames = data.len() / ch;
    let to_write = frames.min(prod.slots());
    if to_write == 0 {
        return false;
    }
    if let Ok(mut chunk) = prod.write_chunk(to_write) {
        let (s1, s2) = chunk.as_mut_slices();
        let inv = 1.0 / ch as f32;
        for (i, slot) in s1.iter_mut().chain(s2.iter_mut()).enumerate() {
            let base = i * ch;
            let mut sum = 0.0f32;
            for c in 0..ch {
                sum += data[base + c];
            }
            *slot = sum * inv;
        }
        chunk.commit_all();
        return true;
    }
    false
}

fn push_mono_i16(prod: &mut Producer<f32>, data: &[i16], ch: usize) -> bool {
    let frames = data.len() / ch;
    let to_write = frames.min(prod.slots());
    if to_write == 0 {
        return false;
    }
    if let Ok(mut chunk) = prod.write_chunk(to_write) {
        let (s1, s2) = chunk.as_mut_slices();
        let inv = 1.0 / (ch as f32 * 32768.0);
        for (i, slot) in s1.iter_mut().chain(s2.iter_mut()).enumerate() {
            let base = i * ch;
            let mut sum = 0.0f32;
            for c in 0..ch {
                sum += data[base + c] as f32;
            }
            *slot = sum * inv;
        }
        chunk.commit_all();
        return true;
    }
    false
}

fn push_mono_u16(prod: &mut Producer<f32>, data: &[u16], ch: usize) -> bool {
    let frames = data.len() / ch;
    let to_write = frames.min(prod.slots());
    if to_write == 0 {
        return false;
    }
    if let Ok(mut chunk) = prod.write_chunk(to_write) {
        let (s1, s2) = chunk.as_mut_slices();
        let inv = 1.0 / (ch as f32 * 32768.0);
        for (i, slot) in s1.iter_mut().chain(s2.iter_mut()).enumerate() {
            let base = i * ch;
            let mut sum = 0.0f32;
            for c in 0..ch {
                sum += data[base + c] as f32 - 32768.0;
            }
            *slot = sum * inv;
        }
        chunk.commit_all();
        return true;
    }
    false
}

fn build_mono_output_stream(
    dev: &cpal::Device,
    cfg: StreamConfig,
    format: SampleFormat,
    channels: usize,
    mut cons: Consumer<f32>,
    stream_error: Arc<Mutex<Option<String>>>,
    error_label: &'static str,
) -> Result<Stream, cpal::Error> {
    let err_fn = move |_err: cpal::Error| {
        if let Ok(mut slot) = stream_error.try_lock()
            && slot.is_none()
        {
            *slot = Some(error_label.to_owned());
        }
    };
    let ch = channels.max(1);
    match format {
        SampleFormat::F32 => dev.build_output_stream(
            cfg,
            move |out: &mut [f32], _| pull_mono_f32(&mut cons, out, ch),
            err_fn,
            None,
        ),
        SampleFormat::I16 => dev.build_output_stream(
            cfg,
            move |out: &mut [i16], _| pull_mono_i16(&mut cons, out, ch),
            err_fn,
            None,
        ),
        SampleFormat::U16 => dev.build_output_stream(
            cfg,
            move |out: &mut [u16], _| pull_mono_u16(&mut cons, out, ch),
            err_fn,
            None,
        ),
        _ => dev.build_output_stream(
            cfg,
            move |out: &mut [f32], _| pull_mono_f32(&mut cons, out, ch),
            err_fn,
            None,
        ),
    }
}

fn pull_mono_f32(cons: &mut Consumer<f32>, out: &mut [f32], ch: usize) {
    let frames = out.len() / ch;
    let avail = cons.slots().min(frames);
    let mut written = 0usize;
    if avail > 0
        && let Ok(chunk) = cons.read_chunk(avail)
    {
        let (s1, s2) = chunk.as_slices();
        for &sample in s1.iter().chain(s2.iter()) {
            let base = written * ch;
            for c in 0..ch {
                out[base + c] = sample;
            }
            written += 1;
        }
        chunk.commit_all();
    }
    if written < frames {
        out[written * ch..].fill(0.0);
    }
}

fn pull_mono_i16(cons: &mut Consumer<f32>, out: &mut [i16], ch: usize) {
    let frames = out.len() / ch;
    let avail = cons.slots().min(frames);
    let mut written = 0usize;
    if avail > 0
        && let Ok(chunk) = cons.read_chunk(avail)
    {
        let (s1, s2) = chunk.as_slices();
        for &sample in s1.iter().chain(s2.iter()) {
            let v = (sample.clamp(-1.0, 1.0) * 32767.0) as i16;
            let base = written * ch;
            for c in 0..ch {
                out[base + c] = v;
            }
            written += 1;
        }
        chunk.commit_all();
    }
    if written < frames {
        out[written * ch..].fill(0);
    }
}

fn pull_mono_u16(cons: &mut Consumer<f32>, out: &mut [u16], ch: usize) {
    let frames = out.len() / ch;
    let avail = cons.slots().min(frames);
    let mut written = 0usize;
    if avail > 0
        && let Ok(chunk) = cons.read_chunk(avail)
    {
        let (s1, s2) = chunk.as_slices();
        for &sample in s1.iter().chain(s2.iter()) {
            let v = ((sample.clamp(-1.0, 1.0) * 32767.0) + 32768.0) as u16;
            let base = written * ch;
            for c in 0..ch {
                out[base + c] = v;
            }
            written += 1;
        }
        chunk.commit_all();
    }
    if written < frames {
        out[written * ch..].fill(32768);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linear_resampler_preserves_dc_and_length_ratio() {
        let mut r = LinearResampler::new(44_100, 48_000);
        let chunk = vec![0.5f32; 441];
        let mut out = Vec::new();
        for _ in 0..10 {
            r.process(&chunk, &mut out);
        }
        assert!(
            (out.len() as isize - 4800).abs() <= 4,
            "expected ~4800 samples, got {}",
            out.len()
        );
        // After the first boundary sample, steady DC should stay exact
        assert!(out[4..].iter().all(|&s| (s - 0.5).abs() < 1e-4));
    }
}
