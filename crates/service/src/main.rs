#[cfg(test)]
mod ipc_tests;
mod output_names;
mod retention;
mod store;
use alixer_core::{
    reconcile::{self, Checkpoint},
    *,
};
use alixer_protocol::*;
use anyhow::{Context, Result, bail};
use std::{
    collections::BTreeSet,
    io::{BufRead, BufReader, Read, Write},
    os::unix::{
        fs::{DirBuilderExt, PermissionsExt},
        net::{UnixListener, UnixStream},
    },
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use store::{Saved, Store};
static STOP: AtomicBool = AtomicBool::new(false);
extern "C" fn stop(_: libc::c_int) {
    STOP.store(true, Ordering::Relaxed);
}
struct Published {
    revision: AtomicU64,
    metering: Arc<alixer_audio::Metering>,
    insert_uris: Mutex<BTreeSet<String>>,
}
impl Published {
    fn new(revision: u64) -> Self {
        Self {
            revision: AtomicU64::new(revision),
            metering: Arc::default(),
            insert_uris: Mutex::new(BTreeSet::new()),
        }
    }
    fn sync_scene(&self, scene: &Scene, force: bool) {
        let prev = self.revision.swap(scene.revision, Ordering::Relaxed);
        if !force && prev == scene.revision {
            return;
        }
        let uris: BTreeSet<String> = scene
            .strips
            .iter()
            .flat_map(|s| s.inserts.iter().map(|i| i.uri.clone()))
            .collect();
        let mut guard = self.insert_uris.lock().unwrap_or_else(|e| e.into_inner());
        if *guard != uris {
            *guard = uris;
        }
    }
    fn catalog_uris(&self) -> BTreeSet<String> {
        let mut uris: BTreeSet<String> = alixer_core::effects::Effect::ALL
            .into_iter()
            .flat_map(|effect| [1, 2].into_iter().filter_map(move |ch| effect.uri(ch)))
            .collect();
        uris.extend(
            self.insert_uris
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .cloned(),
        );
        uris
    }
}
struct Subscription(Arc<alixer_audio::Metering>);
impl Subscription {
    fn new(metering: Arc<alixer_audio::Metering>) -> Self {
        metering.subscribers.fetch_add(1, Ordering::Relaxed);
        Self(metering)
    }
}
impl Drop for Subscription {
    fn drop(&mut self) {
        self.0.subscribers.fetch_sub(1, Ordering::Relaxed);
    }
}
struct Incoming {
    request: Request,
    known_generation: Option<u64>,
    reply: mpsc::Sender<(Reply, u64)>,
}
fn private_dir(path: &std::path::Path) -> Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true).mode(0o700);
    builder.create(path)?;
    let m = std::fs::symlink_metadata(path)?;
    if !m.is_dir() || m.file_type().is_symlink() {
        bail!("Unsafe directory {}", path.display());
    }
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    Ok(())
}
fn main() -> Result<()> {
    migrate_legacy_state()?;
    let offline = std::env::args().any(|a| a == "--offline");
    let state = state_dir();
    private_dir(&state)?;
    let runtime = runtime_dir();
    private_dir(&runtime)?;
    // flock covers startup and stale socket cleanup; a second service cannot unlink a live listener.
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(runtime.join("lock"))?;
    use std::os::fd::AsRawFd;
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        bail!("Alixer is already running");
    }
    let mut store = Store::open(&state.join("state.sqlite3"))?;
    let mut saved = store.load()?;
    // Device controls are authoritative across service downtime.
    saved.checkpoint.observation.outputs.clear();
    let socket = runtime.join("control.sock");
    if socket.exists() {
        std::fs::remove_file(&socket)?;
    }
    let listener = UnixListener::bind(&socket)?;
    std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600))?;
    let (tx, rx) = mpsc::sync_channel::<Incoming>(32);
    let public = Arc::new(Published::new(saved.scene.revision));
    public.sync_scene(&saved.scene, true);
    let published = public.clone();
    std::thread::spawn(move || {
        for connection in listener.incoming() {
            match connection {
                Ok(stream) => {
                    let tx = tx.clone();
                    let public = published.clone();
                    std::thread::spawn(move || {
                        if let Err(e) = serve(stream, tx, public) {
                            eprintln!("IPC: {e:#}");
                        }
                    });
                }
                Err(e) => {
                    eprintln!("IPC listener: {e}");
                    break;
                }
            }
        }
    });
    unsafe {
        libc::signal(libc::SIGTERM, stop as *const () as libc::sighandler_t);
        libc::signal(libc::SIGINT, stop as *const () as libc::sighandler_t);
    }
    let mut backend = if offline {
        None
    } else {
        Some(alixer_audio::Backend::start(public.metering.clone())?)
    };
    let mut actual = Arc::<Observation>::default();
    let mut observation_seen = false;
    let mut status = if offline {
        "Offline mode".to_string()
    } else {
        "Connecting to PipeWire".to_string()
    };
    let mut peaks = vec![];
    let mut apply_dirty = true;
    let mut generation = 0u64;
    let mut pending = None;
    let mut channel_peaks = vec![];
    let mut plugin_meters = vec![];
    let mut last_cleanup = Instant::now();
    // Metadata is immutable for a running service; knob drags must not rescan LV2 bundles.
    let mut plugin_metadata = std::collections::BTreeMap::new();
    if let Err(e) = output_names::write(&saved.scene, &output_names::config_path()) {
        eprintln!("Output names: {e:#}");
    }
    eprintln!("Alixer listening on {}", socket.display());
    while !STOP.load(Ordering::Relaxed) {
        if let Some(backend) = &backend {
            let mut latest = None;
            let mut state_changed = false;
            while let Ok(mut update) = backend.updates.try_recv() {
                if !update.states.is_empty() {
                    capture_states(&mut saved, std::mem::take(&mut update.states));
                    state_changed = true;
                }
                latest = Some(update);
            }
            if state_changed {
                store.save(&saved, None)?;
                apply_dirty = true;
                generation += 1;
            }
            if let Some(update) = latest {
                if status != update.status { generation += 1; }
                status = update.status;
                peaks = update.peaks;
                channel_peaks = update.channel_peaks;
                plugin_meters = update.plugin_meters;
                if status.starts_with("Disconnected") {
                    apply_dirty = true;
                    // Unknown activity must not age channels towards deletion.
                    saved.retention.absent_since.clear();
                    observation_seen = false;
                }
                // A disconnect is not a new baseline and cannot erase a usable observation.
                if status.starts_with("Connected") || status.starts_with("Audio error") {
                    let changed = !observation_seen ||
                        (!Arc::ptr_eq(&actual, &update.observation) && actual != update.observation);
                    actual = update.observation;
                    if changed {
                        generation += 1;
                        observation_seen = true;
                        let reconciled = reconcile::reconcile(
                            &saved.scene,
                            &saved.checkpoint,
                            &actual,
                            &saved.conflicts,
                        );
                        saved.retention.protect_changed_routes(&saved.scene, &reconciled.scene);
                        saved.scene = reconciled.scene;
                        saved.conflicts = reconciled.conflicts;
                        saved.checkpoint = Checkpoint {
                            observation: (*actual).clone(),
                            bindings: reconciled.bindings,
                        };
                        let present = active_stream_ids(&actual, &saved.checkpoint).into_iter().collect();
                        retention::observe(&mut saved, &present, unix_seconds());
                        store.save(&saved, None)?;
                        apply_dirty = true;
                    }
                }
            }
        }
        if let Some(incoming) = pending.take().or_else(|| rx.try_recv().ok()) {
            let request = incoming.request;
            let result: Result<Payload> = (|| {
                if request.version != VERSION {
                    bail!("Unsupported protocol version {}", request.version);
                }
                match &request.command {
                    Command::Snapshot if request.compact && request.revision == Some(saved.scene.revision) && incoming.known_generation == Some(generation) => Ok(Payload::Meters(Meters {
                        peaks: peaks.clone(),
                        channel_peaks: channel_peaks.clone(),
                        plugin_meters: plugin_meters.clone(),
                    })),
                    Command::Snapshot => Ok(Payload::Snapshot(Snapshot {
                        active_streams: Some(active_stream_ids(&actual, &saved.checkpoint)),
                        scene: saved.scene.clone(),
                        observation: (*actual).clone(),
                        conflicts: saved.conflicts.clone(),
                        status: status.clone(),
                        peaks: peaks.clone(),
                        channel_peaks: channel_peaks.clone(),
                        plugin_meters: plugin_meters.clone(),
                    })),
                    Command::Plugins => {
                        unreachable!("Catalog discovery is handled by the IPC worker")
                    }
                    Command::Subscribe => Ok(Payload::Accepted),
                    Command::ApplyOutputNames => {
                        if offline {
                            bail!("Cannot restart WirePlumber in offline mode");
                        }
                        output_names::write(&saved.scene, &output_names::config_path())?;
                        output_names::apply()?;
                        Ok(Payload::Accepted)
                    }
                    Command::Edit(edit) => {
                        if request.revision != Some(saved.scene.revision) {
                            bail!("Stale revision; refresh before editing");
                        }
                        if let Edit::Gain { strip, .. } | Edit::Mute { strip, .. } = edit {
                            if let Some(key) = saved
                                .scene
                                .strip(*strip)
                                .filter(|s| s.kind == alixer_core::StripKind::Output)
                                .and_then(|s| s.output_key.as_ref())
                            {
                                if !status.starts_with("Connected")
                                    || !actual.outputs.iter().any(|o| &o.key == key)
                                {
                                    bail!("Output is offline; device controls are unavailable");
                                }
                            }
                        }
                        let mut parameter_default = None;
                        match edit {
                            Edit::AddInsert { strip, uri } => {
                                let s = saved.scene.strip(*strip).context("Unknown strip")?;
                                let plugin = alixer_lv2::validate(
                                    &Insert {
                                        id: Id::new_v4(),
                                        uri: uri.clone(),
                                        bypass: false,
                                        controls: Default::default(),
                                        state: None,
                                    },
                                    s.channels.len(),
                                )?;
                                plugin_metadata.insert((uri.clone(), s.channels.len()), plugin);
                            }
                            Edit::SetControl {
                                strip,
                                insert,
                                symbol,
                                value,
                            } => {
                                let s = saved.scene.strip(*strip).context("Unknown strip")?;
                                let slot = s
                                    .inserts
                                    .iter()
                                    .find(|i| i.id == *insert)
                                    .context("Unknown insert")?;
                                let key = (slot.uri.clone(), s.channels.len());
                                if !plugin_metadata.contains_key(&key) {
                                    plugin_metadata.insert(
                                        key.clone(),
                                        alixer_lv2::validate(slot, s.channels.len())?,
                                    );
                                }
                                let plugin = &plugin_metadata[&key];
                                let port = plugin
                                    .ports
                                    .iter()
                                    .find(|p| &p.symbol == symbol && p.control && p.input)
                                    .context("Unknown control")?;
                                parameter_default = Some(port.default.clamp(port.min, port.max));
                                if !value.is_finite() || *value < port.min || *value > port.max {
                                    bail!("Control outside plugin range");
                                }
                            }
                            _ => {}
                        }
                        if let Some(id) = edit.control_strip() {
                            commit_control(&mut saved, &store, backend.as_ref(), id, edit, parameter_default)?;
                            return Ok(Payload::Accepted);
                        }
                        let mut next = saved.clone();
                        next.retention.protect_edit(&next.scene, edit);
                        next.scene.edit(edit.clone())?;
                        store.save(&next, Some(&serde_json::to_string(&request.command)?))?;
                        saved = next;
                        if matches!(edit, Edit::Rename { .. } | Edit::ResetOutputName { .. }) {
                            output_names::write(&saved.scene, &output_names::config_path())?;
                        }
                        Ok(Payload::Accepted)
                    }
                    Command::Resolve { conflict, restore } => {
                        if request.revision != Some(saved.scene.revision) {
                            bail!("Stale revision; refresh before editing");
                        }
                        let c = saved
                            .conflicts
                            .iter()
                            .find(|c| c.id == *conflict)
                            .cloned()
                            .context("Unknown conflict")?;
                        let mut next = saved.clone();
                        if let Some(id) = c.strip {
                            next.retention.protected.insert(id);
                        }
                        if !restore {
                            if let Some(strip) = c.strip {
                                reconcile::replace_outputs(&mut next.scene, strip, &c.current);
                            }
                        }
                        next.conflicts.retain(|c| c.id != *conflict);
                        next.scene.revision += 1;
                        next.scene.validate()?;
                        store.save(&next, Some(&serde_json::to_string(&request.command)?))?;
                        saved = next;
                        Ok(Payload::Accepted)
                    }
                }
            })();
            if result.is_ok()
                && matches!(request.command, Command::Edit(_) | Command::Resolve { .. })
            {
                apply_dirty |= !matches!(&request.command, Command::Edit(edit) if edit.control_strip().is_some());
                generation += 1;
            }
            let reply = Reply {
                version: VERSION,
                id: request.id,
                revision: saved.scene.revision,
                result: result.map_err(|e| format!("{e:#}")),
            };
            let _ = incoming.reply.send((reply, generation));
        }
        if last_cleanup.elapsed() >= Duration::from_secs(retention::SWEEP_SECONDS) {
            last_cleanup = Instant::now();
            if observation_seen && status.starts_with("Connected") {
                let before_retention = saved.retention.clone();
                let present = active_stream_ids(&actual, &saved.checkpoint).into_iter().collect();
                retention::observe(&mut saved, &present, unix_seconds());
                let removed = retention::sweep(&mut saved, unix_seconds())?;
                if removed > 0 || saved.retention != before_retention {
                    store.save(&saved, None)?;
                }
                if removed > 0 {
                    eprintln!("Removed {removed} default playback channels absent for {} seconds", retention::RETENTION_SECONDS);
                    apply_dirty = true;
                    generation += 1;
                    peaks.retain(|(id, _)| saved.scene.strip(*id).is_some());
                    channel_peaks.retain(|(id, _)| saved.scene.strip(*id).is_some());
                }
            }
        }
        if apply_dirty {
            if let Some(backend) = &backend {
                let suspended = saved.conflicts.iter().filter_map(|c| c.strip).collect();
                backend.send(alixer_audio::Command::Apply(alixer_audio::Apply {
                    scene: saved.scene.clone(),
                    bindings: saved.checkpoint.bindings.clone(),
                    suspended,
                    state_dir: state.clone(),
                }))?;
            }
            apply_dirty = false;
        }
        public.sync_scene(&saved.scene, false);
        // IPC wakes us immediately; audio observations arrive at 10 Hz. Avoid
        // serializing and copying an unchanged scene on a 100 Hz polling loop.
        pending = rx.recv_timeout(Duration::from_millis(100)).ok();
    }
    if let Some(backend) = &mut backend {
        capture_states(&mut saved, backend.shutdown());
    }
    store.save(&saved, None)?;
    // No application mute changes: persistent ingress sinks become silent when this
    // process's DSP links disappear, preserving explicit outside mute independently.
    std::fs::remove_file(socket)?;
    Ok(())
}
fn commit_control(saved: &mut Saved, store: &Store, backend: Option<&alixer_audio::Backend>,
    id: Id, edit: &Edit, parameter_default: Option<f32>) -> Result<()> {
    let mut previous = control_values(&saved.scene, edit, id)?;
    saved.scene.edit_control(edit.clone())?;
    // The audio callback can consume the change during the disk flush. The
    // client receives its acknowledgement only after the journal is durable.
    let result = (|| -> Result<()> {
        if let Some(backend) = backend {
            backend.send(alixer_audio::Command::Controls(control_values(&saved.scene, edit, id)?))?;
        }
        store.save_control(saved.scene.revision, edit)
    })();
    if let Err(error) = result {
        previous.clone().apply_to(&mut saved.scene);
        saved.scene.revision -= 1;
        if let Some(backend) = backend {
            // The saved scene can omit a parameter that has its LV2 default.
            if let (alixer_audio::Controls::Strip { strip, .. }, Edit::SetControl { insert, symbol, .. }, Some(default))
                = (&mut previous, edit, parameter_default)
            {
                if let Some(slot) = strip.inserts.iter_mut().find(|i| i.id == *insert) {
                    slot.controls.entry(symbol.clone()).or_insert(default);
                }
            }
            backend.send(alixer_audio::Command::Controls(previous))?;
        }
        return Err(error);
    }
    saved.retention.protect_edit(&saved.scene, edit);
    Ok(())
}

fn control_values(scene: &Scene, edit: &Edit, id: Id) -> Result<alixer_audio::Controls> {
    if let Edit::SetAuxSend { aux, .. } = edit {
        return Ok(alixer_audio::Controls::Routes(scene.routes.iter()
            .filter(|r| r.source == id && r.destination == Destination::Bus(*aux)).cloned().collect()));
    }
    let strip = scene.strip(id).context("Unknown strip")?;
    Ok(alixer_audio::Controls::Strip { strip: strip.clone(), device: device_control(strip, edit) })
}

fn device_control(strip: &Strip, edit: &Edit) -> Option<alixer_audio::OutputControl> {
    if strip.kind != StripKind::Output { return None; }
    let (gain, mute) = match edit {
        Edit::Gain { .. } => (Some(strip.gain), None),
        Edit::Mute { .. } => (None, Some(strip.mute)),
        _ => return None,
    };
    Some(alixer_audio::OutputControl {
        key: strip.output_key.clone()?, gain, mute, balance: strip.output_balance.clone(),
    })
}

fn unix_seconds() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}
fn active_stream_ids(actual: &Observation, checkpoint: &Checkpoint) -> Vec<Id> {
    actual
        .streams
        .iter()
        .filter_map(|stream| {
            checkpoint
                .bindings
                .get(&reconcile::runtime_key(&stream.runtime))
                .copied()
        })
        .collect::<BTreeSet<_>>().into_iter().collect()
}

fn capture_states(saved: &mut Saved, states: Vec<alixer_audio::PluginState>) {
    for state in states {
        if let Some(strip) = saved.scene.strips.iter_mut().find(|s| s.id == state.strip) {
            if let Some(insert) = strip.inserts.iter_mut().find(|i| i.id == state.insert) {
                insert.state = Some(state.path);
            }
        }
    }
}
#[derive(serde::Serialize)]
#[serde(tag = "type", content = "value")]
enum CatalogPayload<T> {
    Plugins(T),
}
#[derive(serde::Serialize)]
struct CatalogReply<T> {
    version: u32,
    id: u64,
    revision: u64,
    result: std::result::Result<CatalogPayload<T>, String>,
}
fn serve(stream: UnixStream, tx: mpsc::SyncSender<Incoming>, public: Arc<Published>) -> Result<()> {
    serve_with_catalog(stream, tx, public, |public| {
        alixer_lv2::catalog_for_uris(&public.catalog_uris())
    })
}
fn serve_with_catalog<T: serde::Serialize>(
    mut stream: UnixStream,
    tx: mpsc::SyncSender<Incoming>,
    public: Arc<Published>,
    catalog: impl Fn(&Published) -> Result<T>,
) -> Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(30)))?;
    stream.set_write_timeout(Some(Duration::from_secs(2)))?;
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut known_generation = None;
    let mut line = String::new();
    let mut write_buf = Vec::new();
    loop {
        line.clear();
        let count = reader
            .by_ref()
            .take((MAX_FRAME + 1) as u64)
            .read_line(&mut line)?;
        if count == 0 {
            return Ok(());
        }
        if count > MAX_FRAME {
            bail!("IPC frame exceeds limit");
        }
        let request: Request = serde_json::from_str(&line)?;
        if matches!(request.command, Command::Plugins) {
            // Lilv scans on this connection's worker, leaving reconciliation,
            // edits, snapshots and audio controls running on the main loop.
            let result = if request.version != VERSION {
                Err(format!("Unsupported protocol version {}", request.version))
            } else {
                catalog(&public)
                    .map(CatalogPayload::Plugins)
                    .map_err(|e| format!("{e:#}"))
            };
            let mut reply = CatalogReply {
                version: VERSION,
                id: request.id,
                revision: public.revision.load(Ordering::Relaxed),
                result,
            };
            write_buf.clear();
            serde_json::to_writer(&mut write_buf, &reply)?;
            if write_buf.len() + 1 > MAX_CATALOG_FRAME {
                reply.result = Err("Plugin catalog exceeds the 32 MiB response limit".into());
                write_buf.clear();
                serde_json::to_writer(&mut write_buf, &reply)?;
            }
            write_buf.push(b'\n');
            stream.write_all(&write_buf)?;
            drop(reply);
            if write_buf.capacity() > 64 * 1024 {
                write_buf = Vec::new();
            }
            alixer_lv2::trim_heap();
            continue;
        }
        let subscribe = matches!(request.command, Command::Subscribe);
        if subscribe && request.version != VERSION { bail!("Unsupported protocol version"); }
        let _subscription = subscribe.then(|| Subscription::new(public.metering.clone()));
        let mut request = request;
        if subscribe { request.command = Command::Snapshot; }
        if !subscribe && matches!(request.command, Command::Snapshot) { public.metering.request(); }
        loop {
            let (reply_tx, reply_rx) = mpsc::channel();
            let refreshing = matches!(request.command, Command::Snapshot);
            tx.send(Incoming {
                known_generation,
                request: request.clone(),
                reply: reply_tx,
            })?;
            let (reply, generation) = reply_rx.recv_timeout(Duration::from_secs(10))?;
            if refreshing && reply.result.is_ok() { known_generation = Some(generation); }
            write_reply(&mut stream, &mut write_buf, &reply)?;
            if !subscribe { break; }
            request.revision = Some(reply.revision);
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

fn write_reply(stream: &mut UnixStream, frame: &mut Vec<u8>, reply: &Reply) -> Result<()> {
    frame.clear();
    serde_json::to_writer(&mut *frame, reply)?;
    frame.push(b'\n');
    stream.write_all(frame)?;
    Ok(())
}
