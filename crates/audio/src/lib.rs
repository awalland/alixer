//! Native PipeWire graph observer and controller. All proxies stay on one thread.
pub mod cleanup;
mod render;
mod system_sounds;
use alixer_core::{reconcile::runtime_key, *};
use anyhow::Result;
use pipewire as pw;
use pw::{properties::properties, proxy::Listener, types::ObjectType};
use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    io::{Read, Write, ErrorKind},
    os::unix::net::UnixStream,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

#[derive(Clone, Debug)]
pub struct Apply {
    pub scene: Scene,
    pub bindings: BTreeMap<String, Id>,
    pub suspended: BTreeSet<Id>,
    pub state_dir: PathBuf,
}
#[derive(Clone, Debug)]
pub struct OutputControl {
    pub key: String,
    pub gain: Option<f32>,
    pub mute: Option<bool>,
    pub balance: Vec<f32>,
}

/// Only changes to the compiled audio graph require rebuilding it. Keep this
/// explicit so new presentation fields cannot accidentally interrupt playback.
fn topology_signature(apply: &Apply) -> String {
    let mut strips: Vec<_> = apply
        .scene
        .strips
        .iter()
        .filter(|s| s.kind != StripKind::SystemSounds)
        .map(|s| {
            (
                s.id,
                &s.kind,
                &s.output_key,
                &s.input_key,
                &s.channels,
                s.inserts
                    .iter()
                    .map(|i| (i.id, &i.uri, i.bypass))
                    .collect::<Vec<_>>(),
            )
        })
        .collect();
    strips.sort_by_key(|s| s.0);
    let mut routes: Vec<_> = apply
        .scene
        .routes
        .iter()
        .map(|r| {
            (
                r.id,
                r.source,
                &r.destination,
                r.source_channel,
                r.target_channel,
            )
        })
        .collect();
    routes.sort_by_key(|r| r.0);
    serde_json::to_string(&(strips, routes, &apply.suspended))
        .expect("Audio topology contains only serializable identifiers and channel layouts")
}
#[derive(Clone, Debug)]
pub struct PluginState {
    pub strip: Id,
    pub insert: Id,
    pub path: String,
}
#[derive(Clone, Debug)]
pub struct Update {
    pub observation: Arc<Observation>,
    pub status: String,
    pub peaks: Vec<(Id, f32)>,
    pub channel_peaks: Vec<(Id, Vec<f32>)>,
    pub plugin_meters: Vec<(Id, String, f32)>,
    pub states: Vec<PluginState>,
}
/// Metering follows consumers, rather than the lifetime of the audio engine.
#[derive(Default)]
pub struct Metering {
    pub subscribers: AtomicUsize,
    requested: AtomicBool,
    polling: AtomicBool,
}
impl Metering {
    pub fn request(&self) {
        self.requested.store(true, Ordering::Relaxed);
    }
    pub fn enabled(&self) -> bool {
        self.subscribers.load(Ordering::Relaxed) > 0
            || self.requested.load(Ordering::Relaxed)
            || self.polling.load(Ordering::Relaxed)
    }
    /// Only the control thread reads the clock. Keep preview links and RT meters
    /// enabled between GUI polls, including normal IPC/scheduler jitter. A single
    /// CLI snapshot still releases preview links after this short grace period.
    fn refresh_polling(&self, last_request: &mut Option<Instant>, now: Instant) {
        if self.requested.swap(false, Ordering::Relaxed) {
            *last_request = Some(now);
        }
        self.polling.store(
            last_request.is_some_and(|last| now.duration_since(last) < Duration::from_secs(1)),
            Ordering::Relaxed,
        );
    }
}

#[cfg(test)]
mod metering_tests {
    use super::*;

    #[test]
    fn polling_keeps_metering_enabled_between_requests_and_expires_afterwards() {
        let metering = Metering::default();
        let start = Instant::now();
        let mut last = None;
        assert!(!metering.enabled());
        for tick in 0..30 {
            // Poll every 200 ms against the 100 ms controller timer. Previously
            // every other tick disconnected the preview's audio links.
            if tick % 2 == 0 {
                metering.request();
            }
            metering.refresh_polling(&mut last, start + Duration::from_millis(tick * 100));
            assert!(metering.enabled(), "metering interrupted at tick {tick}");
        }
        metering.refresh_polling(&mut last, start + Duration::from_secs(4));
        assert!(!metering.enabled(), "closed clients must release preview inputs");
    }

    #[test]
    fn subscriptions_and_new_requests_survive_polling_expiry() {
        let metering = Metering::default();
        let start = Instant::now();
        let mut last = None;
        metering.subscribers.store(1, Ordering::Relaxed);
        metering.refresh_polling(&mut last, start);
        assert!(metering.enabled());
        metering.subscribers.store(0, Ordering::Relaxed);
        assert!(!metering.enabled());
        // A request arriving after the timer's refresh remains pending, rather
        // than being erased at the end of that timer callback.
        metering.request();
        assert!(metering.enabled());
        metering.refresh_polling(&mut last, start + Duration::from_secs(1));
        assert!(metering.enabled());
    }
}
pub enum Command {
    Apply(Apply),
    Controls(Controls),
}

#[derive(Clone)]
pub enum Controls {
    Routes(Vec<Route>),
    Strip { strip: Strip, device: Option<OutputControl> },
}

impl Controls {
    pub fn apply_to(self, scene: &mut Scene) {
        match self {
            Self::Strip { strip, .. } => {
                if let Some(saved) = scene.strips.iter_mut().find(|s| s.id == strip.id) {
                    *saved = strip;
                }
            }
            Self::Routes(routes) => {
                for route in routes {
                    if let Some(saved) = scene.routes.iter_mut().find(|r| r.id == route.id) {
                        *saved = route;
                    }
                }
            }
        }
    }
}

pub struct Backend {
    commands: mpsc::Sender<Command>,
    wake: UnixStream,
    pub updates: mpsc::Receiver<Update>,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<Vec<PluginState>>>,
}
impl Backend {
    pub fn send(&self, command: Command) -> Result<()> {
        let needs_wake = !matches!(command, Command::Apply(_));
        self.commands.send(command)?;
        if !needs_wake { return Ok(()); }
        loop {
            match (&self.wake).write(&[1]) {
                Ok(_) => return Ok(()),
                Err(error) if error.kind() == ErrorKind::WouldBlock => return Ok(()),
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(error) => return Err(error.into()),
            }
        }
    }

    pub fn start(metering: Arc<Metering>) -> Result<Self> {
        let (wake, reader) = UnixStream::pair()?;
        wake.set_nonblocking(true)?;
        reader.set_nonblocking(true)?;
        let (commands, rx) = mpsc::channel();
        let (tx, updates) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = stop.clone();
        let thread = std::thread::spawn(move || {
            let rx = Rc::new(rx);
            loop {
                if stopping.load(Ordering::Acquire) {
                    return vec![];
                }
                match run(&reader, rx.clone(), tx.clone(), stopping.clone(), metering.clone()) {
                    Ok(states) => return states,
                    Err(e) => {
                        let _ = tx.send(Update {
                            observation: Arc::default(),
                            status: format!("Disconnected: {e:#}"),
                            peaks: vec![],
                            channel_peaks: vec![],
                            plugin_meters: vec![],
                            states: vec![],
                        });
                    }
                }
                std::thread::sleep(Duration::from_secs(1));
            }
        });
        Ok(Self {
            commands,
            wake,
            updates,
            stop,
            thread: Some(thread),
        })
    }
    pub fn shutdown(&mut self) -> Vec<PluginState> {
        self.stop.store(true, Ordering::Release);
        self.thread
            .take()
            .and_then(|t| t.join().ok())
            .unwrap_or_default()
    }
}
impl Drop for Backend {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum ObjectKind {
    #[default]
    Other,
    Client,
    Node,
    Port,
    Link,
    Metadata,
}
#[derive(Clone, Default)]
struct Raw {
    kind: ObjectKind,
    props: BTreeMap<String, String>,
    running: bool,
    idle_after: Option<Instant>,
    volume: f32,
    mute: bool,
    channel_volumes: Vec<f32>,
    control_revision: u64,
    // Pre-parsed numeric properties to avoid repeated string parsing on Graph queries.
    client_id: Option<u32>,
    node_id: Option<u32>,
    port_id: Option<u32>,
    port_out: Option<bool>,
    link_output_node: Option<u32>,
    link_input_node: Option<u32>,
    link_output_port: Option<u32>,
    link_input_port: Option<u32>,
}
impl Raw {
    fn refresh_parsed(&mut self) {
        self.client_id = self.props.get("client.id").and_then(|s| s.parse().ok());
        self.node_id = self.props.get("node.id").and_then(|s| s.parse().ok());
        self.port_id = self.props.get("port.id").and_then(|s| s.parse().ok());
        self.port_out = self
            .props
            .get("port.direction")
            .and_then(|d| match d.as_str() {
                "out" => Some(true),
                "in" => Some(false),
                _ => None,
            });
        self.link_output_node = self
            .props
            .get("link.output.node")
            .and_then(|s| s.parse().ok());
        self.link_input_node = self
            .props
            .get("link.input.node")
            .and_then(|s| s.parse().ok());
        self.link_output_port = self
            .props
            .get("link.output.port")
            .and_then(|s| s.parse().ok());
        self.link_input_port = self
            .props
            .get("link.input.port")
            .and_then(|s| s.parse().ok());
    }
}
#[derive(Default)]
struct Graph {
    dirty: bool,
    objects: BTreeMap<u32, Raw>,
    nodes_by_name: BTreeMap<String, u32>,
    nodes_by_serial: BTreeMap<String, u32>,
    ports_by_node: BTreeMap<(u32, bool), Vec<u32>>,
    links_by_input_node: BTreeMap<u32, Vec<u32>>,
    links_by_output_node: BTreeMap<u32, Vec<u32>>,
    node_links: BTreeMap<(u32, u32), usize>,
    port_links: BTreeMap<(u32, u32), usize>,
    epoch: String,
    targets: BTreeMap<u32, String>,
    playback_targets: BTreeMap<u32, String>,
    playback_ready: BTreeMap<u32, String>,
    system_targets: BTreeMap<u32, String>,
    system_ready: BTreeMap<u32, String>,
    saved_targets: Option<String>,
    metadata_replaced: bool,
}
impl Graph {
    fn index_object(&mut self, id: u32, raw: &Raw) {
        match raw.kind {
            ObjectKind::Node => {
                if let Some(name) = raw.props.get("node.name") {
                    self.nodes_by_name.insert(name.clone(), id);
                }
                if let Some(serial) = raw.props.get("object.serial") {
                    self.nodes_by_serial.insert(serial.clone(), id);
                }
            }
            ObjectKind::Port => {
                if let (Some(node), Some(out)) = (raw.node_id, raw.port_out) {
                    self.ports_by_node.entry((node, out)).or_default().push(id);
                }
            }
            ObjectKind::Link => {
                if let Some(target) = raw.link_input_node {
                    self.links_by_input_node.entry(target).or_default().push(id);
                }
                if let Some(source) = raw.link_output_node {
                    self.links_by_output_node.entry(source).or_default().push(id);
                }
                if let (Some(src), Some(dst)) = (raw.link_output_node, raw.link_input_node) {
                    *self.node_links.entry((src, dst)).or_insert(0) += 1;
                }
                if let (Some(sp), Some(tp)) = (raw.link_output_port, raw.link_input_port) {
                    *self.port_links.entry((sp, tp)).or_insert(0) += 1;
                }
            }
            _ => {}
        }
    }
    fn unindex_object(&mut self, id: u32, raw: &Raw) {
        match raw.kind {
            ObjectKind::Node => {
                if let Some(name) = raw.props.get("node.name") {
                    if self.nodes_by_name.get(name) == Some(&id) {
                        self.nodes_by_name.remove(name);
                    }
                }
                if let Some(serial) = raw.props.get("object.serial") {
                    if self.nodes_by_serial.get(serial) == Some(&id) {
                        self.nodes_by_serial.remove(serial);
                    }
                }
            }
            ObjectKind::Port => {
                if let (Some(node), Some(out)) = (raw.node_id, raw.port_out) {
                    if let Some(list) = self.ports_by_node.get_mut(&(node, out)) {
                        list.retain(|&p| p != id);
                        if list.is_empty() {
                            self.ports_by_node.remove(&(node, out));
                        }
                    }
                }
            }
            ObjectKind::Link => {
                if let Some(target) = raw.link_input_node {
                    if let Some(list) = self.links_by_input_node.get_mut(&target) {
                        list.retain(|&l| l != id);
                        if list.is_empty() {
                            self.links_by_input_node.remove(&target);
                        }
                    }
                }
                if let Some(source) = raw.link_output_node {
                    if let Some(list) = self.links_by_output_node.get_mut(&source) {
                        list.retain(|&l| l != id);
                        if list.is_empty() {
                            self.links_by_output_node.remove(&source);
                        }
                    }
                }
                if let (Some(src), Some(dst)) = (raw.link_output_node, raw.link_input_node) {
                    if let Some(count) = self.node_links.get_mut(&(src, dst)) {
                        *count = count.saturating_sub(1);
                        if *count == 0 {
                            self.node_links.remove(&(src, dst));
                        }
                    }
                }
                if let (Some(sp), Some(tp)) = (raw.link_output_port, raw.link_input_port) {
                    if let Some(count) = self.port_links.get_mut(&(sp, tp)) {
                        *count = count.saturating_sub(1);
                        if *count == 0 {
                            self.port_links.remove(&(sp, tp));
                        }
                    }
                }
            }
            _ => {}
        }
    }
    fn insert_object(&mut self, id: u32, mut raw: Raw) {
        if let Some(old) = self.objects.remove(&id) {
            self.unindex_object(id, &old);
        }
        raw.refresh_parsed();
        self.index_object(id, &raw);
        self.objects.insert(id, raw);
    }
    fn remove_object(&mut self, id: u32) -> Option<Raw> {
        let removed = self.objects.remove(&id)?;
        self.unindex_object(id, &removed);
        Some(removed)
    }
    fn node_by_name(&self, name: &str) -> Option<u32> {
        self.nodes_by_name.get(name).copied()
    }
    fn node_by_serial(&self, serial: &str) -> Option<u32> {
        self.nodes_by_serial.get(serial).copied()
    }
    fn expire_activity(&mut self, now: Instant) {
        for node in self.objects.values_mut() {
            if node.idle_after.is_some_and(|deadline| now >= deadline) {
                node.idle_after = None;
                self.dirty = true;
            }
        }
    }
    /// A retained ingress may outlive its application, or contain a paused
    /// stream. Its monitor must not drive the mixer just because it still exists.
    fn has_running_source(&self, target: u32) -> bool {
        self.links_by_input_node.get(&target).is_some_and(|links| {
            links.iter().any(|link_id| {
                self.objects
                    .get(link_id)
                    .and_then(|link| link.link_output_node)
                    .and_then(|source| self.objects.get(&source))
                    .is_some_and(|source| source.running || source.idle_after.is_some())
            })
        })
    }
    /// Paused streams still own their sink. Only collect endpoints with no
    /// incoming links, independently of the nodes' running/suspended state.
    fn has_incoming_link(&self, target: u32) -> bool {
        self.links_by_input_node
            .get(&target)
            .is_some_and(|links| !links.is_empty())
    }
    fn unused_playback_ingresses(&self, needed: &BTreeSet<String>) -> Vec<(u32, String)> {
        self.objects
            .iter()
            .filter_map(|(&id, node)| {
                if node.kind != ObjectKind::Node {
                    return None;
                }
                let name = node.props.get("node.name")?;
                (node.props.get("media.class").map(String::as_str) == Some("Audio/Sink")
                    && (name.starts_with("alixer.input.") || name.starts_with("lixer.input."))
                    && !needed.contains(name)
                    && !self.has_incoming_link(id))
                .then(|| (id, name.clone()))
            })
            .collect()
    }
    fn has_link(&self, source: u32, target: u32) -> bool {
        self.node_links.contains_key(&(source, target))
    }
    fn has_port_link(&self, source: u32, target: u32) -> bool {
        self.port_links.contains_key(&(source, target))
    }
    fn ports(&self, node: u32, output: bool) -> Vec<(u32, String, String)> {
        let Some(ids) = self.ports_by_node.get(&(node, output)) else {
            return vec![];
        };
        let mut ports: Vec<_> = ids
            .iter()
            .filter_map(|id| {
                let o = self.objects.get(id)?;
                Some((
                    *id,
                    o.port_id.unwrap_or(*id),
                    o.props.get("port.name").cloned().unwrap_or_default(),
                    o.props
                        .get("audio.channel")
                        .cloned()
                        .unwrap_or_else(|| "MONO".into()),
                ))
            })
            .collect();
        // Global registry IDs can be reused in the opposite order after hotplug.
        // The node-local port ID defines the channel order.
        ports.sort_by_key(|(_, local_id, _, _)| *local_id);
        ports
            .into_iter()
            .map(|(id, _, name, channel)| (id, name, channel))
            .collect()
    }
    fn observation(&self) -> Observation {
        let mut result = Observation::default();
        for (&id, node) in &self.objects {
            if node.kind != ObjectKind::Node {
                continue;
            }
            let name = node.props.get("node.name").cloned().unwrap_or_default();
            let class = node
                .props
                .get("media.class")
                .map(String::as_str)
                .unwrap_or_default();
            if name.starts_with("alixer.") || name.starts_with("lixer.") {
                continue;
            }
            if matches!(class, "Audio/Source" | "Audio/Source/Virtual")
                && !name.ends_with(".monitor")
                && node.props.get("device.class").map(String::as_str) != Some("monitor")
            {
                let ports = self.ports(id, true);
                if !ports.is_empty() {
                    result.inputs.push(Input {
                        key: name,
                        name: node
                            .props
                            .get("node.description")
                            .cloned()
                            .unwrap_or_default(),
                        channels: ports.iter().map(|p| p.2.clone()).collect(),
                    });
                }
            } else if class == "Audio/Sink" {
                let ports = self.ports(id, false);
                result.outputs.push(Output {
                    key: name,
                    name: node
                        .props
                        .get("node.description")
                        .cloned()
                        .unwrap_or_default(),
                    channels: ports.iter().map(|p| p.2.clone()).collect(),
                    volume: node.volume
                        * node
                            .channel_volumes
                            .iter()
                            .copied()
                            .reduce(f32::max)
                            .unwrap_or(1.0),
                    mute: node.mute,
                    channel_volumes: node
                        .channel_volumes
                        .iter()
                        .map(|v| v * node.volume)
                        .collect(),
                    control_revision: node.control_revision,
                });
            } else if class == "Stream/Output/Audio"
                && node.props.get("stream.monitor").map(String::as_str) != Some("true")
            {
                let ports = self.ports(id, true);
                if ports.is_empty() {
                    continue;
                }
                let mut targets = vec![];
                let mut managed = None;
                if let Some(link_ids) = self.links_by_output_node.get(&id) {
                    let mut cached_target_ports: BTreeMap<u32, Vec<(u32, String, String)>> =
                        BTreeMap::new();
                    for link_id in link_ids {
                        let Some(link) = self.objects.get(link_id) else {
                            continue;
                        };
                        let Some(target) = link.link_input_node else {
                            continue;
                        };
                        if let Some(sink) = self.objects.get(&target) {
                            let key = sink.props.get("node.name").cloned().unwrap_or_default();
                            managed = sink
                                .props
                                .get("alixer.strip")
                                .or_else(|| sink.props.get("lixer.strip"))
                                .and_then(|s| s.parse().ok())
                                .or(managed);
                            let sc = ports
                                .iter()
                                .position(|p| Some(p.0) == link.link_output_port)
                                .unwrap_or(0);
                            let target_ports = cached_target_ports
                                .entry(target)
                                .or_insert_with(|| self.ports(target, false));
                            let tc = target_ports
                                .iter()
                                .position(|p| Some(p.0) == link.link_input_port)
                                .unwrap_or(0);
                            targets.push((key, sc, tc));
                        }
                    }
                }
                targets.sort();
                targets.dedup();
                // Admission records policy's destination before any application
                // link exists. Use the same channel matching as normal routing.
                if targets.is_empty() && !self.playback_ready.contains_key(&id) {
                    if let Some(target) = self.playback_targets.get(&id) {
                        if let Some(target_id) = self.node_by_name(target) {
                            let target_ports = self.ports(target_id, false);
                            for (sc, (_, _, source)) in ports.iter().enumerate() {
                                for (tc, (_, _, dest)) in target_ports.iter().enumerate() {
                                    if source == dest
                                        || (ports.len() == 1
                                            && matches!(dest.as_str(), "FL" | "FR" | "MONO"))
                                        || (target_ports.len() == 1
                                            && matches!(source.as_str(), "FL" | "FR"))
                                    {
                                        targets.push((target.clone(), sc, tc));
                                    }
                                }
                            }
                        }
                    }
                }
                if targets.is_empty() {
                    managed = self
                        .targets
                        .get(&id)
                        .and_then(|name| {
                            name.strip_prefix("alixer.input.")
                                .or_else(|| name.strip_prefix("lixer.input."))
                        })
                        .and_then(|id| id.parse().ok())
                        .or(managed);
                }
                let client_props = node
                    .client_id
                    .and_then(|cid| self.objects.get(&cid))
                    .filter(|o| o.kind == ObjectKind::Client)
                    .map(|o| &o.props);
                result.streams.push(StreamObservation {
                    runtime: RuntimeId {
                        epoch: self.epoch.clone(),
                        serial: node
                            .props
                            .get("object.serial")
                            .cloned()
                            .unwrap_or_else(|| id.to_string()),
                    },
                    identity: stream_identity(
                        &node.props,
                        client_props,
                        ports.iter().map(|p| p.2.clone()).collect(),
                    ),
                    volume: node.volume
                        * node
                            .channel_volumes
                            .iter()
                            .copied()
                            .reduce(f32::max)
                            .unwrap_or(1.0),
                    mute: node.mute,
                    targets,
                    managed,
                });
            }
        }
        result
    }
}
struct Preview {
    render: render::Render,
    signature: String,
    rate: u32,
}

fn disconnect_filter(graph: &Graph, links: &mut BTreeMap<(u32, u32), pw::link::Link>, name: &str) {
    let Some(id) = graph.node_by_name(name) else {
        return;
    };
    let ports: BTreeSet<_> = graph
        .ports(id, true)
        .into_iter()
        .chain(graph.ports(id, false))
        .map(|port| port.0)
        .collect();
    links.retain(|(source, target), _| !ports.contains(source) && !ports.contains(target));
}

/// Preview filters have no outputs and no shared link group with playback or
/// each other. Opening meters must never merge capture clocks into playback.
fn sync_previews(
    core: &pw::core::CoreRc,
    graph: &Graph,
    apply: &Apply,
    metering: &Arc<Metering>,
    previews: &mut BTreeMap<Id, Preview>,
    links: &mut BTreeMap<(u32, u32), pw::link::Link>,
    linked: &mut BTreeSet<(u32, u32)>,
) -> Result<()> {
    let wanted: BTreeSet<_> = apply
        .scene
        .strips
        .iter()
        .filter(|s| {
            metering.enabled()
                && s.kind == StripKind::Input
                && !apply.suspended.contains(&s.id)
                && !apply.scene.routes.iter().any(|r| r.source == s.id)
                && s.input_key
                    .as_ref()
                    .is_some_and(|key| graph.node_by_name(key).is_some())
        })
        .map(|s| s.id)
        .collect();
    previews.retain(|id, preview| {
        if wanted.contains(id) {
            return true;
        }
        disconnect_filter(graph, links, &preview.render.name);
        false
    });
    for strip in apply.scene.strips.iter().filter(|s| wanted.contains(&s.id)) {
        let signature = serde_json::to_string(&(
            &strip.channels,
            &strip.input_key,
            strip
                .inserts
                .iter()
                .map(|i| (i.id, &i.uri, i.bypass))
                .collect::<Vec<_>>(),
        ))?;
        let rate = previews.get(&strip.id).map_or(48000, |p| p.render.rate());
        let rebuild = previews
            .get(&strip.id)
            .is_none_or(|p| p.signature != signature || p.rate != rate);
        if rebuild {
            if let Some(old) = previews.remove(&strip.id) {
                disconnect_filter(graph, links, &old.render.name);
            }
            let mut scene = apply.scene.clone();
            scene.strips = vec![strip.clone()];
            scene.routes.clear();
            let render = render::Render::new_preview(core, &scene, rate, metering.clone())?;
            previews.insert(
                strip.id,
                Preview {
                    render,
                    signature,
                    rate,
                },
            );
        }
        let preview = &previews[&strip.id];
        preview.render.update_controls(&apply.scene);
        let source = strip.input_key.as_ref().expect("preview input has a source");
        let Some(id) = graph.node_by_name(source) else {
            continue;
        };
        let Some(preview_id) = graph.node_by_name(&preview.render.name) else {
            continue;
        };
        let ports = graph.ports(id, true);
        let target_ports = graph.ports(preview_id, false);
        for (ch, expected) in strip.channels.iter().enumerate() {
            let matches: Vec<_> = ports
                .iter()
                .filter(|(_, _, channel)| channel == expected)
                .collect();
            let port = ports
                .get(ch)
                .filter(|(_, _, channel)| channel == expected)
                .or_else(|| if matches.len() == 1 { Some(matches[0]) } else { None });
            if let (Some((sp, _, _)), Some(input)) = (port, preview.render.input_name(strip.id, ch))
            {
                if let Some((tp, _, _)) = target_ports.iter().find(|p| p.1 == input) {
                    wire_ports(core, linked, links, *sp, *tp);
                }
            }
        }
    }
    Ok(())
}

fn run(
    wake: &UnixStream,
    rx: Rc<mpsc::Receiver<Command>>,
    tx: mpsc::Sender<Update>,
    stop: Arc<AtomicBool>,
    metering: Arc<Metering>,
) -> Result<Vec<PluginState>> {
    pw::init();
    let mainloop = pw::main_loop::MainLoopRc::new(None)?;
    let context = pw::context::ContextRc::new(&mainloop, None)?;
    let core = context.connect_rc(Some(
        properties! {"application.name"=>"Alixer","application.id"=>"org.alixer.Engine"},
    ))?;
    let registry = core.get_registry_rc()?;
    let graph = Rc::new(RefCell::new(Graph::default()));
    let proxies: Rc<RefCell<BTreeMap<u32, (pw::node::Node, Box<dyn Listener>)>>> = Rc::default();
    let client_proxies: Rc<RefCell<BTreeMap<u32, (pw::client::Client, Box<dyn Listener>)>>> =
        Rc::default();
    let metadata: Rc<RefCell<Option<pw::metadata::Metadata>>> = Rc::default();
    let metadata_listener: Rc<RefCell<Option<Box<dyn Listener>>>> = Rc::default();
    let ready = Rc::new(Cell::new(false));
    let failed = Rc::new(Cell::new(false));
    let g = graph.clone();
    let f = failed.clone();
    let ml = mainloop.clone();
    let r = ready.clone();
    let _core_listener = core
        .add_listener_local()
        .info(move |info| {
            let mut graph = g.borrow_mut();
            graph.epoch = info.cookie().to_string();
            graph.dirty = true;
        })
        .done(move |_, _| {
            r.set(true);
        })
        .error(move |id, _, _, message| {
            eprintln!("PipeWire {id}: {message}");
            if id == 0 {
                f.set(true);
                ml.quit();
            }
        })
        .register();
    // Creation is asynchronous. Stop suppressing retries once the node appears;
    // this also lets us recreate a sink removed externally while its app lives.
    let pending_ingresses = Rc::new(RefCell::new(BTreeSet::<String>::new()));
    let pending = pending_ingresses.clone();
    let reg = registry.clone();
    let g = graph.clone();
    let keep = proxies.clone();
    let keep_clients = client_proxies.clone();
    let md = metadata.clone();
    let md_listener = metadata_listener.clone();
    let _listener = registry
        .add_listener_local()
        .global(move |obj| {
            let Some(props) = obj.props else { return };
            let kind = match obj.type_ {
                ObjectType::Client => ObjectKind::Client,
                ObjectType::Node => ObjectKind::Node,
                ObjectType::Port => ObjectKind::Port,
                ObjectType::Link => ObjectKind::Link,
                ObjectType::Metadata => ObjectKind::Metadata,
                _ => return,
            };
            let props: BTreeMap<String, String> =
                props.iter().map(|(k, v)| (k.into(), v.into())).collect();
            {
                let mut graph = g.borrow_mut();
                graph.dirty = true;
                graph.insert_object(
                    obj.id,
                    Raw {
                        kind,
                        props: props.clone(),
                        running: false,
                        idle_after: None,
                        volume: 1.0,
                        mute: false,
                        channel_volumes: vec![],
                        control_revision: 0,
                        ..Default::default()
                    },
                );
            }
            if obj.type_ == ObjectType::Client {
                if let Ok(client) = reg.bind::<pw::client::Client, _>(obj) {
                    let id = obj.id;
                    let ginfo = g.clone();
                    let listener = client
                        .add_listener_local()
                        .info(move |info| {
                            if let Some(properties) = info.props() {
                                let mut graph = ginfo.borrow_mut();
                                if let Some(raw) = graph.objects.get_mut(&id) {
                                    for (k, v) in properties.iter() {
                                        raw.props.insert(k.into(), v.into());
                                    }
                                    graph.dirty = true;
                                }
                            }
                        })
                        .register();
                    keep_clients
                        .borrow_mut()
                        .insert(obj.id, (client, Box::new(listener)));
                }
            } else if obj.type_ == ObjectType::Node {
                if let Some(name) = props.get("node.name") {
                    pending.borrow_mut().remove(name);
                }
                let Ok(node) = reg.bind::<pw::node::Node, _>(obj) else {
                    return;
                };
                let id = obj.id;
                let ginfo = g.clone();
                let gparam = g.clone();
                let listener = node
                    .add_listener_local()
                    .info(move |info| {
                        let mut graph = ginfo.borrow_mut();
                        graph.dirty = true;
                        let mut updated_name = None;
                        let mut updated_serial = None;
                        if let Some(raw) = graph.objects.get_mut(&id) {
                            if info.change_mask().contains(pw::node::NodeChangeMask::STATE) {
                                let running = matches!(info.state(), pw::node::NodeState::Running);
                                if raw.running && !running {
                                    // Graph edits can briefly idle a live stream. Keep
                                    // its path intact while PipeWire settles.
                                    raw.idle_after = Some(Instant::now() + Duration::from_millis(500));
                                } else if running {
                                    raw.idle_after = None;
                                }
                                raw.running = running;
                            }
                            if let Some(properties) = info.props() {
                                for (k, v) in properties.iter() {
                                    if k == "node.name" {
                                        updated_name = Some((raw.props.get("node.name").cloned(), v.to_owned()));
                                    } else if k == "object.serial" {
                                        updated_serial = Some((raw.props.get("object.serial").cloned(), v.to_owned()));
                                    } else if k == "client.id" {
                                        raw.client_id = v.parse().ok();
                                    }
                                    raw.props.insert(k.into(), v.into());
                                }
                            }
                        }
                        if let Some((old, new)) = updated_name {
                            if old.as_deref() != Some(new.as_str()) {
                                if let Some(old) = old {
                                    if graph.nodes_by_name.get(&old) == Some(&id) {
                                        graph.nodes_by_name.remove(&old);
                                    }
                                }
                                graph.nodes_by_name.insert(new, id);
                            }
                        }
                        if let Some((old, new)) = updated_serial {
                            if old.as_deref() != Some(new.as_str()) {
                                if let Some(old) = old {
                                    if graph.nodes_by_serial.get(&old) == Some(&id) {
                                        graph.nodes_by_serial.remove(&old);
                                    }
                                }
                                graph.nodes_by_serial.insert(new, id);
                            }
                        }
                    })
                    .param(move |_, _, _, _, pod| {
                        let Some(pod) = pod else { return };
                        gparam.borrow_mut().dirty = true;
                        if let Ok((_, pw::spa::pod::Value::Object(value))) =
                            pw::spa::pod::deserialize::PodDeserializer::deserialize_any_from(
                                pod.as_bytes(),
                            )
                        {
                            if let Some(raw) = gparam.borrow_mut().objects.get_mut(&id) {
                                raw.control_revision = raw.control_revision.wrapping_add(1);
                                for prop in value.properties {
                                    match (prop.key, prop.value) {
                                        (
                                            pw::spa::sys::SPA_PROP_volume,
                                            pw::spa::pod::Value::Float(v),
                                        ) => raw.volume = v,
                                        (
                                            pw::spa::sys::SPA_PROP_channelVolumes,
                                            pw::spa::pod::Value::ValueArray(
                                                pw::spa::pod::ValueArray::Float(v),
                                            ),
                                        ) => raw.channel_volumes = v,
                                        (
                                            pw::spa::sys::SPA_PROP_mute,
                                            pw::spa::pod::Value::Bool(v),
                                        ) => raw.mute = v,
                                        _ => {}
                                    }
                                }
                            }
                        }
                    })
                    .register();
                let is_internal = props
                    .get("node.name")
                    .is_some_and(|n| n.starts_with("alixer.") || n.starts_with("lixer."));
                let wants_props = !is_internal
                    && matches!(
                        props.get("media.class").map(String::as_str),
                        Some("Audio/Sink" | "Stream/Output/Audio")
                    );
                if wants_props {
                    node.subscribe_params(&[pw::spa::param::ParamType::Props]);
                }
                keep.borrow_mut().insert(obj.id, (node, Box::new(listener)));
            } else if obj.type_ == ObjectType::Metadata
                && props.get("metadata.name").map(String::as_str) == Some("default")
            {
                if let Ok(m) = reg.bind::<pw::metadata::Metadata, _>(obj) {
                    let graph = g.clone();
                    let listener = m
                        .add_listener_local()
                        .property(move |subject, key, _, value| {
                            if key == Some("alixer.playback.target") || key == Some("alixer.playback.ready") {
                                let mut graph = graph.borrow_mut();
                                graph.dirty = true;
                                let entries = if key == Some("alixer.playback.target") { &mut graph.playback_targets } else { &mut graph.playback_ready };
                                if let Some(value) = value { entries.insert(subject, value.into()); }
                                else { entries.remove(&subject); }
                            } else if key == Some("alixer.system-sounds.ready") {
                                let mut graph = graph.borrow_mut();
                                graph.dirty = true;
                                if let Some(value) = value { graph.system_ready.insert(subject, value.into()); }
                                else { graph.system_ready.remove(&subject); }
                            } else if key == Some("alixer.system-sounds.target") {
                                let mut graph = graph.borrow_mut();
                                graph.dirty = true;
                                if let Some(value) = value { graph.system_targets.insert(subject, value.into()); }
                                else { graph.system_targets.remove(&subject); }
                            } else if subject == 0 && key == Some("alixer.saved-targets") {
                                graph.borrow_mut().saved_targets = value.map(str::to_owned);
                            } else if key == Some("target.object") {
                                graph.borrow_mut().dirty = true;
                                if let Some(value) = value {
                                    graph.borrow_mut().targets.insert(subject, value.into());
                                } else {
                                    graph.borrow_mut().targets.remove(&subject);
                                }
                            }
                            0
                        })
                        .register();
                    *md_listener.borrow_mut() = Some(Box::new(listener));
                    *md.borrow_mut() = Some(m);
                }
            }
        })
        .global_remove({
            let g = graph.clone();
            let keep = proxies.clone();
            let keep_clients = client_proxies.clone();
            let md = metadata.clone();
            let md_listener = metadata_listener.clone();
            move |id| {
                let removed = {
                    let mut graph = g.borrow_mut();
                    graph.dirty = true;
                    let removed = graph.remove_object(id);
                    graph.playback_targets.remove(&id);
                    graph.playback_ready.remove(&id);
                    graph.system_targets.remove(&id);
                    graph.system_ready.remove(&id);
                    graph.targets.remove(&id);
                    removed
                };
                if removed.is_some_and(|raw| {
                    raw.kind == ObjectKind::Metadata
                        && raw.props.get("metadata.name").map(String::as_str) == Some("default")
                }) {
                    // WirePlumber owns this object. A replacement needs a new
                    // proxy/listener, and none of the removed object's values
                    // may describe the new session's routing.
                    md_listener.borrow_mut().take();
                    md.borrow_mut().take();
                    let mut graph = g.borrow_mut();
                    graph.metadata_replaced = true;
                    graph.targets.clear();
                    graph.saved_targets = None;
                    graph.playback_targets.clear();
                    graph.playback_ready.clear();
                    graph.system_targets.clear();
                    graph.system_ready.clear();
                }
                keep.borrow_mut().remove(&id);
                keep_clients.borrow_mut().remove(&id);
            }
        })
        .register();
    core.sync(0)?;
    struct Controller {
        desired: Option<Apply>,
        cached_topology: String,
        cached_saved_targets: String,
        controls_dirty: bool,
        render: Option<render::Render>,
        previews: BTreeMap<Id, Preview>,
        sounds: system_sounds::Sounds,
        signature: String,
        links: BTreeMap<(u32, u32), pw::link::Link>,
        ingresses: BTreeMap<String, pw::node::Node>,
        render_error: String,
        states: Vec<PluginState>,
        rate: u32,
    }
    let controller = Rc::new(RefCell::new(Controller {
        desired: None,
        cached_topology: String::new(),
        cached_saved_targets: String::new(),
        controls_dirty: false,
        render: None,
        previews: BTreeMap::new(),
        sounds: system_sounds::Sounds::default(),
        signature: String::new(),
        links: BTreeMap::new(),
        ingresses: BTreeMap::new(),
        render_error: String::new(),
        states: vec![],
        rate: 48000,
    }));
    let teardown = controller.clone();
    // Timer callbacks are on the control thread; FFI process callbacks never touch this state.
    let loop_quit = mainloop.clone();
    let updates = tx.clone();
    struct Activity {
        observation: Arc<Observation>,
        recovering_streams: BTreeMap<String, Id>,
        topology_pending: bool,
        had_consumers: bool,
        latency_overflow: bool,
        last_meter_request: Option<Instant>,
    }
    let activity = RefCell::new(Activity {
        observation: Arc::default(),
        recovering_streams: BTreeMap::new(),
        topology_pending: true,
        had_consumers: false,
        latency_overflow: false,
        last_meter_request: None,
    });
    let tick = Rc::new(move |periodic: bool| {
        if stop.load(Ordering::Acquire){loop_quit.quit();return;}
        if !ready.get(){return;}
        // WirePlumber replaces default metadata when it restarts. Keep the
        // existing DSP and saved routing through that gap: temporary link loss
        // is not evidence of an external disconnect.
        if metadata.borrow().is_none() {
            let _ = updates.send(Update {
                observation: activity.borrow().observation.clone(),
                status: "Reconnecting to WirePlumber".into(),
                peaks: vec![], channel_peaks: vec![], plugin_meters: vec![], states: vec![],
            });
            return;
        }
        let mut activity = activity.borrow_mut();
        let Activity { observation: previous_observation, recovering_streams, topology_pending, had_consumers, latency_overflow: previous_overflow, last_meter_request } = &mut *activity;
        let mut state=controller.borrow_mut();
        let Controller{desired,cached_topology,cached_saved_targets,controls_dirty,render,previews,sounds,signature,links,ingresses,render_error,states,rate}=&mut *state;
        if let Some(current)=render.as_mut(){current.reclaim();let observed=current.rate();if observed>0&&observed!=*rate{*rate=observed;signature.clear();*topology_pending=true;}}
        while let Ok(command) = rx.try_recv() {
            let device = match command {
                Command::Apply(apply) => {
                    *topology_pending = true;
                    *controls_dirty = true;
                    *cached_topology = topology_signature(&apply);
                    let targets: Vec<_> = apply
                        .scene
                        .strips
                        .iter()
                        .filter(|s| s.kind == StripKind::Stream)
                        .filter_map(|s| {
                            s.identity.as_ref().map(|i| {
                                serde_json::json!({
                                    "application": i.application, "name": i.name, "target": format!("alixer.input.{}", s.id)
                                })
                            })
                        })
                        .collect();
                    *cached_saved_targets =
                        serde_json::to_string(&targets).expect("saved stream targets are serializable");
                    *desired = Some(apply);
                    None
                }
                Command::Controls(controls) => {
                    let device = match &controls {
                        Controls::Routes(routes) => {
                            if let Some(current) = render.as_ref() {
                                for route in routes { current.update_route(route); }
                            }
                            None
                        }
                        Controls::Strip { strip, device } => {
                            if let Some(current) = render.as_ref() { current.update_strip(strip); }
                            if let Some(preview) = previews.get(&strip.id) { preview.render.update_strip(strip); }
                            if strip.kind == StripKind::SystemSounds { sounds.update_controls(strip); }
                            device.clone()
                        }
                    };
                    if let Some(apply) = desired.as_mut() { controls.apply_to(&mut apply.scene); }
                    device
                }
            };
            if let Some(control) = device {
                let g=graph.borrow();
                if let Some(id) = g.node_by_name(&control.key) {
                    if let (Some(raw), Some((node, _))) = (g.objects.get(&id), proxies.borrow().get(&id)) {
                        if let Err(e) = set_output_control(node, raw, g.ports(id, false).len(), &control) {
                            *render_error = format!("Output control: {e:#}");
                        }
                    }
                }
            }
        }
        if !periodic { return; }
        let graph_changed = {
            let mut graph = graph.borrow_mut();
            graph.expire_activity(Instant::now());
            std::mem::take(&mut graph.dirty)
        };
        metering.refresh_polling(last_meter_request, Instant::now());
        let metering_enabled = metering.enabled();
        let has_consumers = metering_enabled;
        let preview_rate_changed = sounds.rate_changed() || previews.values().any(|p| p.render.rate() != p.rate);
        let latency_overflow = render.as_ref().is_some_and(|r| r.latency_overflow());
        let needs_work = preview_rate_changed || latency_overflow != *previous_overflow || has_consumers != *had_consumers || graph_changed || *topology_pending || !render_error.is_empty();
        if !needs_work && !metering_enabled { return; }
        *had_consumers = has_consumers;
        *previous_overflow = latency_overflow;
        if needs_work {
            if std::mem::take(&mut graph.borrow_mut().metadata_replaced) {
                recovering_streams.extend(previous_observation.streams.iter().filter_map(|stream|
                    Some((runtime_key(&stream.runtime), stream.managed?))));
            }
            let mut observation = graph.borrow().observation();
            // A replacement policy manager announces its metadata before
            // restoring links. Carry managed ownership across that interval.
            recovering_streams.retain(|key, id| {
                let Some(stream) = observation.streams.iter_mut().find(|s| runtime_key(&s.runtime) == *key) else { return false };
                if !stream.targets.is_empty() { return false; }
                stream.managed = Some(*id);
                true
            });
            *previous_observation = Arc::new(observation);
            if let Some(apply)=desired.as_ref() {
            if let Some(metadata) = metadata.borrow().as_ref() {
                if graph.borrow().saved_targets.as_deref() != Some(cached_saved_targets.as_str()) {
                    metadata.set_property(0, "alixer.saved-targets", Some("Spa:String:JSON"), Some(cached_saved_targets));
                }
            }
            let live_strips: BTreeSet<_> = previous_observation.streams.iter()
                .filter_map(|stream| apply.bindings.get(&runtime_key(&stream.runtime)).copied())
                .collect();
            let needed_ingresses: BTreeSet<_> = apply.scene.strips.iter()
                .filter(|s| s.kind == StripKind::Stream && live_strips.contains(&s.id) && !apply.suspended.contains(&s.id))
                .map(|s| format!("alixer.input.{}", s.id)).collect();
            // Saved strips are durable intent, not permanent system devices.
            // Collect legacy endpoints too, but never evict an attached stream.
            for (id, name) in graph.borrow().unused_playback_ingresses(&needed_ingresses) {
                // Tear down owned monitor links before deleting their ports.
                // Otherwise deleting the sink invalidates those server resources
                // while their client proxies still await destruction.
                let ports: BTreeSet<_> = graph.borrow().ports(id, true).into_iter()
                    .chain(graph.borrow().ports(id, false)).map(|p| p.0).collect();
                links.retain(|(source, target), _| !ports.contains(source) && !ports.contains(target));
                // Dropping our own non-lingering proxy already destroys the sink.
                // Only call destroy_global for orphaned/legacy sinks we don't own.
                if ingresses.remove(&name).is_none() {
                    if let Err(e) = registry.destroy_global(id).into_result() {
                        *render_error = format!("Removing unused playback sink: {e}");
                    }
                }
            }
            {
                let g = graph.borrow();
                let pending = pending_ingresses.borrow();
                ingresses.retain(|name, _| pending.contains(name) || g.node_by_name(name).is_some());
            }
            // Presence changes the processing plan even when saved intent is unchanged.
            // Retain plugin instances across these handovers; absent streams are not run.
            let key=format!("{cached_topology}:{live_strips:?}");
            if *signature!=key {
                let rebuild=if let Some(current)=render.as_mut(){
                    match current.reconfigure(&apply.scene,&apply.suspended,&live_strips,*rate){
                        Ok(render::Reconfigure::Applied)=>{*signature=key.clone();*controls_dirty=false;render_error.clear();false}
                        Ok(render::Reconfigure::Busy)=>false,
                        Ok(render::Reconfigure::Rebuild)=>true,
                        Err(e)=>{*render_error=format!("{e:#}");false}
                    }
                }else{true};
                if rebuild {
                links.clear();
                let mut scene=apply.scene.clone();
                if let Some(mut old)=render.take(){
                    let captured=old.checkpoint(&apply.state_dir);
                    for captured in &captured{if let Some(strip)=scene.strips.iter_mut().find(|s|s.id==captured.strip){if let Some(slot)=strip.inserts.iter_mut().find(|s|s.id==captured.insert){slot.state=Some(captured.path.clone());}}}
                    states.extend(captured);
                }
                match render::Render::new(&core,&scene,&apply.suspended,&live_strips,*rate,metering.clone()) {
                    Ok(new)=>{*render=Some(new);*controls_dirty=false;render_error.clear();*signature=key.clone();}
                    Err(e)=>{*render_error=format!("{e:#}");}
                }
                }
            }
            *topology_pending = *signature != key;
            if let Some(render)=render.as_mut() {
                if std::mem::take(controls_dirty) {
                    render.update_controls(&apply.scene);
                }
                let g=graph.borrow();
                links.retain(|&(source, target), _| g.has_port_link(source, target));
                let mut linked = BTreeSet::new();
                if apply.scene.strips.iter().any(|s|s.kind==StripKind::VirtualMic) {
                    let exists = g.node_by_name(MICROPHONE_KEY).is_some();
                    if !exists&&pending_ingresses.borrow_mut().insert(MICROPHONE_KEY.into()) {
                        let props=properties!{"factory.name"=>"support.null-audio-sink","node.name"=>MICROPHONE_KEY,"node.description"=>"Alixer Microphone","media.class"=>"Audio/Source/Virtual","audio.channels"=>"2","audio.position"=>"[ FL FR ]","monitor.passthrough"=>"true","node.virtual"=>"true","object.linger"=>"true","priority.session"=>"-1000","monitor.channel-volumes"=>"false"};
                        // Retain a silent endpoint on ordinary shutdown.
                        // Explicit undeploy removes it; recorders otherwise stay private.
                        match core.create_object::<pw::node::Node>("adapter",&props){Ok(node)=>{ingresses.insert(MICROPHONE_KEY.into(),node);},Err(e)=>{*render_error=e.to_string();pending_ingresses.borrow_mut().remove(MICROPHONE_KEY);}}
                    }
                }
                let render_node = g.node_by_name(&render.name);
                let render_in_ports: BTreeMap<String, u32> = render_node
                    .map(|id| g.ports(id, false).into_iter().map(|(pid, name, _)| (name, pid)).collect())
                    .unwrap_or_default();
                let render_out_ports: BTreeMap<String, u32> = render_node
                    .map(|id| g.ports(id, true).into_iter().map(|(pid, name, _)| (name, pid)).collect())
                    .unwrap_or_default();
                let mut active_sources = BTreeSet::new();
                for strip in apply.scene.strips.iter().filter(|s|s.kind==StripKind::Input && !apply.suspended.contains(&s.id)) {
                    // UI-only previews have separate filters; only an explicit
                    // audio route may attach a capture clock to playback.
                    if !apply.scene.routes.iter().any(|r| r.source == strip.id) { continue; }
                    let Some(source)=strip.input_key.as_ref() else{continue};
                    if let Some(id) = g.node_by_name(source) {
                        active_sources.insert(strip.id);
                        let ports=g.ports(id,true);
                        for (ch,expected) in strip.channels.iter().enumerate() {
                            let matches:Vec<_>=ports.iter().filter(|(_,_,channel)|channel==expected).collect();
                            let port=ports.get(ch).filter(|(_,_,channel)|channel==expected).or_else(||if matches.len()==1{Some(matches[0])}else{None});
                            if let (Some((sp, _, _)), Some(input)) = (port, render.input_name(strip.id, ch)) {
                                if let Some(&tp) = render_in_ports.get(input) {
                                    wire_ports(&core, &mut linked, links, *sp, tp);
                                }
                            }
                        }
                    }
                }
                let mut admissions = Vec::new();
                for strip in apply.scene.strips.iter().filter(|s|s.kind==StripKind::Stream&&live_strips.contains(&s.id)&&!apply.suspended.contains(&s.id)) {
                    let name=format!("alixer.input.{}",strip.id);
                    let ingress = g.node_by_name(&name);
                    if ingress.is_none()&&pending_ingresses.borrow_mut().insert(name.clone()) {
                        let props=properties!{"factory.name"=>"support.null-audio-sink","node.name"=>name.clone(),"node.description"=>format!("Alixer · {}",strip.name),"media.class"=>"Audio/Sink","node.driver"=>"false","audio.channels"=>strip.channels.len().to_string(),"audio.position"=>format!("[ {} ]",strip.channels.join(" ")),"object.linger"=>"false","node.virtual"=>"true","priority.session"=>"-1000","alixer.strip"=>strip.id.to_string(),"monitor.channel-volumes"=>"false"};
                        match core.create_object::<pw::node::Node>("adapter",&props){Ok(node)=>{ingresses.insert(name.clone(),node);},Err(e)=>{*render_error=e.to_string();pending_ingresses.borrow_mut().remove(&name);}}
                    }
                    let Some(ingress)=ingress else{continue};
                    if let Some(m)=metadata.borrow().as_ref() {
                        for stream in &previous_observation.streams {
                            if apply.bindings.get(&runtime_key(&stream.runtime))==Some(&strip.id) {
                                if let Some(id) = g.node_by_serial(&stream.runtime.serial) {
                                    // A legacy ingress can carry the same strip ID.
                                    // Check the actual node link before considering
                                    // this stream connected to the current engine.
                                    if !g.has_link(id,ingress) {
                                        if g.playback_targets.contains_key(&id) || !g.playback_ready.contains_key(&id) {
                                            admissions.push((id, ingress, name.clone(), strip.id));
                                        } else {
                                            m.set_property(id,"target.object",Some("Spa:Id"),Some(&name));
                                        }
                                    }
                                }
                            }
                        }
                    }
                    // Keep paused applications attached, but only connect the
                    // monitor while an application is actually producing audio.
                    if !g.has_running_source(ingress) && !admissions.iter().any(|(_, sink, _, _)| *sink == ingress) { continue; }
                    active_sources.insert(strip.id);
                    let monitors=g.ports(ingress,true);
                    for (ch, (sp, _, _)) in monitors.iter().enumerate() {
                        if let Some(input) = render.input_name(strip.id, ch) {
                            if let Some(&tp) = render_in_ports.get(input) {
                                wire_ports(&core, &mut linked, links, *sp, tp);
                            }
                        }
                    }
                }
                // Only link outputs reachable from currently wired sources so
                // unused hardware sinks stay suspended and out of the clock domain.
                let wired_outputs = active_outputs(&apply.scene, &active_sources);
                let mut cached_output_ports: BTreeMap<&str, Vec<(u32, String, String)>> = BTreeMap::new();
                for (output,ch,port) in &render.outputs {
                    if !wired_outputs.contains(output.as_str()) { continue; }
                    let Some(&sp) = render_out_ports.get(port) else { continue };
                    let Some(id) = g.node_by_name(output) else { continue };
                    let expected=apply.scene.strips.iter().find(|s|s.output_key.as_ref()==Some(output)).and_then(|s|s.channels.get(*ch));
                    let ports = cached_output_ports
                        .entry(output.as_str())
                        .or_insert_with(|| g.ports(id, false));
                    let target=if let Some(expected)=expected{
                        ports.get(*ch).filter(|(_,_,channel)|channel==expected).or_else(||{
                            let mut matches=ports.iter().filter(|(_,_,channel)|channel==expected);
                            let first=matches.next();if matches.next().is_none(){first}else{None}
                        })
                    }else{ports.get(*ch)};
                    if let Some((tp, _, _)) = target {
                        wire_ports(&core, &mut linked, links, sp, *tp);
                    }
                }
                // Release only after every monitor channel and output link is
                // visible in the server graph, rather than merely requested.
                if let Some(m) = metadata.borrow().as_ref() {
                    if !admissions.is_empty() {
                        let links_ready = linked.iter().all(|&(source, target)| g.has_port_link(source, target));
                        for (id, ingress, name, strip) in admissions {
                            let monitors = g.ports(ingress, true);
                            let channels = apply.scene.strip(strip).map_or(0, |s| s.channels.len());
                            let input_ready = channels > 0 && monitors.len() == channels
                                && monitors.iter().enumerate().all(|(ch, (source, _, _))| {
                                    render.input_name(strip, ch).is_some_and(|input| {
                                        render_in_ports.get(input).is_some_and(|&target| {
                                            linked.contains(&(*source, target))
                                                && g.has_port_link(*source, target)
                                        })
                                    })
                                });
                            if input_ready && links_ready {
                                if g.playback_targets.contains_key(&id) && g.playback_ready.get(&id) != Some(&name) {
                                    m.set_property(id, "alixer.playback.ready", Some("Spa:String"), Some(&name));
                                }
                                m.set_property(id, "target.object", Some("Spa:Id"), Some(&name));
                            }
                        }
                    }
                }
                if let Err(e) = sync_previews(&core, &g, apply, &metering, previews, links, &mut linked) {
                    *render_error = format!("Input preview: {e:#}");
                }
                if let Err(e) = sounds.sync(&core, &g, &apply.scene, &metering, metadata.borrow().as_ref(), links, &mut linked) {
                    *render_error = format!("System sounds: {e:#}");
                }
                links.retain(|ports, _| linked.contains(ports));
            }
        }
        }
        let observation=previous_observation.clone();
        let status=if !render_error.is_empty(){format!("Audio error: {render_error}")}else if let Some(render)=render.as_ref(){if render.latency_overflow(){"Audio error: plugin compensation exceeds 16384 frames; outputs silenced".into()}else if !render.warnings.is_empty(){format!("Connected · unavailable inserts bypassed: {}",render.warnings.join("; "))}else{format!("Connected to PipeWire · {rate} Hz")}}else{"Connected to PipeWire".into()};
        let (mut peaks, mut channel_peaks, mut plugin_meters) = if metering_enabled {
            (
                render.as_ref().map(|r| r.peaks()).unwrap_or_default(),
                render.as_ref().map(|r| r.channel_peaks()).unwrap_or_default(),
                render.as_ref().map(|r| r.plugin_meters()).unwrap_or_default(),
            )
        } else {
            (vec![], vec![], vec![])
        };
        if metering_enabled {
            peaks.retain(|(id, _)| !previews.contains_key(id));
            channel_peaks.retain(|(id, _)| !previews.contains_key(id));
            if let Some(system) = desired.as_ref().and_then(|a| a.scene.strips.iter().find(|s| s.kind == StripKind::SystemSounds)) {
                peaks.retain(|(id, _)| *id != system.id);
                peaks.push((system.id, sounds.peak()));
            }
            for preview in previews.values() {
                peaks.extend(preview.render.peaks());
                channel_peaks.extend(preview.render.channel_peaks());
                let meters = preview.render.plugin_meters();
                plugin_meters.retain(|(id, _, _)| !meters.iter().any(|(insert, _, _)| insert == id));
                plugin_meters.extend(meters);
            }
        }
        if updates.send(Update{observation,status,peaks,channel_peaks,plugin_meters,states:std::mem::take(states)}).is_err(){loop_quit.quit();}
    });
    let on_wake = tick.clone();
    let wake_source = mainloop.loop_().add_io(wake.try_clone()?, pw::spa::support::system::IoFlags::IN, move |reader| {
        let mut bytes = [0; 256];
        while matches!(reader.read(&mut bytes), Ok(n) if n > 0) {}
        on_wake(false);
    });
    let timer = mainloop.loop_().add_timer(move |_| tick(true));
    timer
        .update_timer(
            Some(Duration::from_millis(150)),
            Some(Duration::from_millis(100)),
        )
        .into_result()?;
    mainloop.run();
    drop(timer);
    drop(wake_source);
    let mut controller = teardown.borrow_mut();
    let path = controller.desired.as_ref().map(|a| a.state_dir.clone());
    let states = if let (Some(mut render), Some(path)) = (controller.render.take(), path) {
        render.checkpoint(&path)
    } else {
        vec![]
    };
    if failed.get() {
        let _ = tx.send(Update {
            observation: Arc::default(),
            status: "Disconnected: audio server restarted".into(),
            peaks: vec![],
            channel_peaks: vec![],
            plugin_meters: vec![],
            states,
        });
        anyhow::bail!("audio server disconnected");
    }
    Ok(states)
}
fn set_output_control(
    node: &pw::node::Node,
    raw: &Raw,
    channels: usize,
    control: &OutputControl,
) -> Result<()> {
    use pw::spa::pod::{Object, Pod, Property, PropertyFlags, Value, ValueArray};
    let mut properties = vec![];
    if let Some(gain) = control.gain {
        let values = balanced_volumes(&raw.channel_volumes, &control.balance, channels, gain);
        properties.push(Property {
            key: pw::spa::sys::SPA_PROP_volume,
            flags: PropertyFlags::empty(),
            value: Value::Float(1.0),
        });
        properties.push(Property {
            key: pw::spa::sys::SPA_PROP_channelVolumes,
            flags: PropertyFlags::empty(),
            value: Value::ValueArray(ValueArray::Float(values)),
        });
    }
    if let Some(mute) = control.mute {
        properties.push(Property {
            key: pw::spa::sys::SPA_PROP_mute,
            flags: PropertyFlags::empty(),
            value: Value::Bool(mute),
        });
    }
    let value = Value::Object(Object {
        type_: pw::spa::sys::SPA_TYPE_OBJECT_Props,
        id: pw::spa::sys::SPA_PARAM_Props,
        properties,
    });
    let bytes = pw::spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &value,
    )?
    .0
    .into_inner();
    node.set_param(
        pw::spa::param::ParamType::Props,
        0,
        Pod::from_bytes(&bytes).ok_or_else(|| anyhow::anyhow!("Invalid control POD"))?,
    );
    Ok(())
}
fn balanced_volumes(values: &[f32], fallback: &[f32], channels: usize, gain: f32) -> Vec<f32> {
    let max = values.iter().copied().reduce(f32::max).unwrap_or(0.0);
    if max > 0.0 {
        values.iter().map(|v| v / max * gain).collect()
    } else if fallback.len() == channels {
        fallback.iter().map(|ratio| ratio * gain).collect()
    } else {
        vec![gain; channels]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ingress_activity_expires_after_pausing_and_disappears_with_source() {
        let mut graph = Graph::default();
        graph.insert_object(2, Raw { kind: ObjectKind::Node, running: true, ..Default::default() });
        graph.insert_object(3, Raw {
            kind: ObjectKind::Link,
            props: BTreeMap::from([
                ("link.input.node".into(), "1".into()),
                ("link.output.node".into(), "2".into()),
            ]),
            ..Default::default()
        });
        assert!(graph.has_running_source(1));
        assert!(!graph.has_running_source(4));
        let deadline = Instant::now() + Duration::from_millis(500);
        let source = graph.objects.get_mut(&2).unwrap();
        source.running = false;
        source.idle_after = Some(deadline);
        graph.expire_activity(deadline - Duration::from_millis(1));
        assert!(graph.has_running_source(1), "brief state transitions keep audio connected");
        assert!(!graph.dirty);
        graph.expire_activity(deadline);
        assert!(!graph.has_running_source(1), "paused streams no longer drive the mixer");
        assert!(graph.dirty);
        graph.objects.get_mut(&2).unwrap().running = true;
        assert!(graph.has_running_source(1));
        graph.remove_object(2);
        assert!(!graph.has_running_source(1));
    }
    #[test]
    fn collects_only_unneeded_unconnected_playback_sinks() {
        let mut graph = Graph::default();
        for (id, name, class) in [
            (1, "alixer.input.saved", "Audio/Sink"),
            (2, "lixer.input.orphan", "Audio/Sink"),
            (3, "alixer.input.paused", "Audio/Sink"),
            (4, "alixer.input.pending-route", "Audio/Sink"),
            (5, "alixer.microphone", "Audio/Source/Virtual"),
            (6, "speakers", "Audio/Sink"),
        ] {
            graph.insert_object(id, Raw {
                kind: ObjectKind::Node,
                props: BTreeMap::from([
                    ("node.name".into(), name.into()),
                    ("media.class".into(), class.into()),
                ]),
                ..Default::default()
            });
        }
        graph.insert_object(10, Raw {
            kind: ObjectKind::Link,
            props: BTreeMap::from([("link.input.node".into(), "3".into())]),
            ..Default::default()
        });
        let needed = BTreeSet::from(["alixer.input.pending-route".into()]);
        assert_eq!(graph.unused_playback_ingresses(&needed), vec![
            (1, "alixer.input.saved".into()), (2, "lixer.input.orphan".into()),
        ]);
        graph.remove_object(10);
        assert!(graph.unused_playback_ingresses(&needed).iter().any(|(id, _)| *id == 3),
            "a paused sink becomes collectible only after its incoming link disappears");
    }
    #[test]
    fn old_and_new_internal_nodes_are_excluded_from_physical_outputs() {
        let mut graph = Graph::default();
        for (id, prefix) in [(1, "lixer"), (2, "alixer")] {
            graph.insert_object(
                id,
                Raw {
                    kind: ObjectKind::Node,
                    props: BTreeMap::from([
                        (
                            "node.name".into(),
                            format!("{prefix}.input.{}", Id::new_v4()),
                        ),
                        ("media.class".into(), "Audio/Sink".into()),
                    ]),
                    ..Default::default()
                },
            );
        }
        assert!(graph.observation().outputs.is_empty());
    }
    #[test]
    fn presentation_and_live_controls_preserve_the_compiled_audio_graph() {
        let source = Strip::new("Music", StripKind::Stream, vec!["FL".into(), "FR".into()]);
        let mut output = Strip::new("Speakers", StripKind::Output, source.channels.clone());
        output.output_key = Some("speakers".into());
        let mut apply = Apply {
            scene: Scene {
                strips: vec![source.clone(), output.clone()],
                routes: vec![Route {
                    id: Id::new_v4(),
                    source: source.id,
                    destination: Destination::Output("speakers".into()),
                    source_channel: 0,
                    target_channel: 0,
                    gain: 1.0,
                    tap: Tap::Post,
                }],
                ..Default::default()
            },
            bindings: BTreeMap::new(),
            suspended: BTreeSet::new(),
            state_dir: PathBuf::new(),
        };
        let signature = topology_signature(&apply);
        apply
            .bindings
            .insert("server:new-stream-incarnation".into(), source.id);
        assert_eq!(
            topology_signature(&apply),
            signature,
            "runtime bindings do not change the DSP graph"
        );
        for edit in [
            Edit::Color {
                strip: source.id,
                color: [35, 24, 151],
            },
            Edit::Color {
                strip: output.id,
                color: [119, 24, 151],
            },
            Edit::Rename {
                strip: output.id,
                name: "Desk".into(),
            },
            Edit::Reorder {
                strips: vec![output.id, source.id],
            },
            Edit::Gain {
                strip: source.id,
                value: 0.5,
            },
            Edit::Mute {
                strip: source.id,
                value: true,
            },
        ] {
            apply.scene.edit(edit).unwrap();
            assert_eq!(topology_signature(&apply), signature);
        }
        apply.scene.routes[0].gain = 0.5;
        apply.scene.routes[0].tap = Tap::Pre;
        assert_eq!(topology_signature(&apply), signature);
        apply.scene.routes[0].target_channel = 1;
        assert_ne!(topology_signature(&apply), signature);
        apply.scene.routes[0].target_channel = 0;
        apply.scene.strips[0].inserts.push(Insert {
            id: Id::new_v4(),
            uri: "urn:test:effect".into(),
            bypass: false,
            controls: BTreeMap::new(),
            state: None,
        });
        let with_insert = topology_signature(&apply);
        assert_ne!(with_insert, signature);
        apply.scene.strips[0].inserts[0]
            .controls
            .insert("gain".into(), 0.5);
        assert_eq!(topology_signature(&apply), with_insert);
        apply.scene.strips[0].inserts[0].bypass = true;
        assert_ne!(topology_signature(&apply), with_insert);
    }
    #[test]
    fn channel_order_survives_reused_global_ids() {
        let mut graph = Graph::default();
        for (global, local, channel) in [(10, 1, "FR"), (20, 0, "FL")] {
            graph.insert_object(
                global,
                Raw {
                    kind: ObjectKind::Port,
                    props: BTreeMap::from([
                        ("node.id".into(), "7".into()),
                        ("port.direction".into(), "in".into()),
                        ("port.id".into(), local.to_string()),
                        ("audio.channel".into(), channel.into()),
                    ]),
                    ..Default::default()
                },
            );
        }
        let ports = graph.ports(7, false);
        assert_eq!(ports[0].2, "FL");
        assert_eq!(ports[1].2, "FR");
    }
    #[test]
    fn master_volume_preserves_channel_balance() {
        assert_eq!(balanced_volumes(&[0.5, 0.25], &[], 2, 0.8), vec![0.8, 0.4]);
        assert_eq!(balanced_volumes(&[0.0, 0.0], &[], 2, 0.8), vec![0.8, 0.8]);
        assert_eq!(
            balanced_volumes(&[0.0, 0.0], &[1.0, 0.5], 2, 0.8),
            vec![0.8, 0.4]
        );
    }
    #[test]
    fn only_outputs_reachable_from_active_sources_are_wired() {
        let active = Strip::new("Music", StripKind::Stream, vec!["MONO".into()]);
        let offline = Strip::new("Old", StripKind::Stream, vec!["MONO".into()]);
        let group = Strip::new("Mix", StripKind::Group, vec!["MONO".into()]);
        let aux = Strip::new("Reverb", StripKind::Aux, vec!["MONO".into()]);
        let unused_bus = Strip::new("Unused", StripKind::Group, vec!["MONO".into()]);
        let route = |source, destination| Route {
            id: Id::new_v4(),
            source,
            destination,
            source_channel: 0,
            target_channel: 0,
            gain: 1.0,
            tap: Tap::Post,
        };
        let scene = Scene {
            strips: vec![
                active.clone(),
                offline.clone(),
                group.clone(),
                aux.clone(),
                unused_bus.clone(),
            ],
            routes: vec![
                route(active.id, Destination::Bus(group.id)),
                route(group.id, Destination::Output("scarlett".into())),
                route(group.id, Destination::Bus(aux.id)),
                route(aux.id, Destination::Output("headphones".into())),
                route(offline.id, Destination::Output("hdmi".into())),
                route(unused_bus.id, Destination::Output("spdif".into())),
            ],
            ..Default::default()
        };
        assert_eq!(
            active_outputs(&scene, &BTreeSet::from([active.id])),
            BTreeSet::from(["scarlett".into(), "headphones".into()])
        );
        assert!(active_outputs(&scene, &BTreeSet::new()).is_empty());
    }
    #[test]
    fn pulse_streams_inherit_client_identity_and_replace_generic_names() {
        let mut graph = Graph::default();
        graph.insert_object(
            282,
            Raw {
                kind: ObjectKind::Client,
                props: BTreeMap::from([
                    ("application.name".into(), "Brave".into()),
                    ("application.process.binary".into(), "frankenbrowser".into()),
                ]),
                ..Default::default()
            },
        );
        graph.insert_object(
            106,
            Raw {
                kind: ObjectKind::Node,
                props: BTreeMap::from([
                    ("client.id".into(), "282".into()),
                    ("media.class".into(), "Stream/Output/Audio".into()),
                    ("media.name".into(), "Playback".into()),
                    ("node.name".into(), "Brave".into()),
                    ("object.serial".into(), "30004".into()),
                ]),
                ..Default::default()
            },
        );
        graph.insert_object(
            215,
            Raw {
                kind: ObjectKind::Port,
                props: BTreeMap::from([
                    ("node.id".into(), "106".into()),
                    ("port.direction".into(), "out".into()),
                    ("port.id".into(), "0".into()),
                    ("audio.channel".into(), "FL".into()),
                ]),
                ..Default::default()
            },
        );
        let obs = graph.observation();
        assert_eq!(obs.streams.len(), 1);
        assert_eq!(obs.streams[0].identity.application, "frankenbrowser");
        assert_eq!(obs.streams[0].identity.name, "Brave");

        // Specific media names (e.g., tab titles) are kept even when client info exists.
        graph.objects.get_mut(&106).unwrap().props.insert(
            "media.name".into(),
            "Some Video - YouTube".into(),
        );
        let obs = graph.observation();
        assert_eq!(obs.streams[0].identity.application, "frankenbrowser");
        assert_eq!(obs.streams[0].identity.name, "Some Video - YouTube");

        // Native node-level application.name takes precedence over client binary.
        graph.objects.get_mut(&106).unwrap().props.insert(
            "application.name".into(),
            "Spotify".into(),
        );
        let obs = graph.observation();
        assert_eq!(obs.streams[0].identity.application, "Spotify");
    }
}
fn non_empty(value: Option<&String>) -> Option<&str> {
    value.map(String::as_str).filter(|s| !s.trim().is_empty())
}
fn is_generic_stream_name(name: &str) -> bool {
    let trimmed = name.trim();
    trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("playback")
        || trimmed.eq_ignore_ascii_case("playback stream")
        || trimmed.eq_ignore_ascii_case("audiostream")
        || trimmed.eq_ignore_ascii_case("audio stream")
}
fn stream_identity(
    node_props: &BTreeMap<String, String>,
    client_props: Option<&BTreeMap<String, String>>,
    channels: Vec<String>,
) -> Identity {
    let node_app = non_empty(node_props.get("application.id"))
        .or_else(|| non_empty(node_props.get("application.process.binary")))
        .or_else(|| non_empty(node_props.get("application.name")));
    let client_app = client_props.and_then(|c| {
        non_empty(c.get("application.id"))
            .or_else(|| non_empty(c.get("application.process.binary")))
            .or_else(|| non_empty(c.get("application.name")))
    });
    let application = node_app
        .or(client_app)
        .or_else(|| non_empty(node_props.get("node.name")))
        .unwrap_or("Unknown application")
        .to_owned();
    let raw_name = non_empty(node_props.get("media.name"))
        .or_else(|| non_empty(node_props.get("node.description")))
        .or_else(|| non_empty(node_props.get("node.name")));
    let app_label = non_empty(node_props.get("application.name"))
        .or_else(|| client_props.and_then(|c| non_empty(c.get("application.name"))))
        .or_else(|| non_empty(node_props.get("node.description")))
        .or_else(|| non_empty(node_props.get("node.name")))
        .or_else(|| client_props.and_then(|c| non_empty(c.get("application.process.binary"))))
        .or_else(|| client_props.and_then(|c| non_empty(c.get("application.id"))));
    let name = match raw_name {
        Some(raw) if !is_generic_stream_name(raw) => raw.to_owned(),
        Some(raw) => app_label.unwrap_or(raw).to_owned(),
        None => app_label.unwrap_or_default().to_owned(),
    };
    Identity {
        application,
        name,
        role: if system_sounds::is_event(node_props) {
            "event".into()
        } else {
            node_props.get("media.role").cloned().unwrap_or_default()
        },
        channels,
    }
}
fn active_outputs(scene: &Scene, active_sources: &BTreeSet<Id>) -> BTreeSet<String> {
    let mut visited = active_sources.clone();
    let mut pending: Vec<Id> = active_sources.iter().copied().collect();
    let mut outputs = BTreeSet::new();
    while let Some(source) = pending.pop() {
        for route in scene.routes.iter().filter(|r| r.source == source) {
            match &route.destination {
                Destination::Output(key) => {
                    outputs.insert(key.clone());
                }
                Destination::Bus(bus) => {
                    if visited.insert(*bus) {
                        pending.push(*bus);
                    }
                }
            }
        }
    }
    outputs
}
fn wire_ports(
    core: &pw::core::CoreRc,
    linked: &mut BTreeSet<(u32, u32)>,
    links: &mut BTreeMap<(u32, u32), pw::link::Link>,
    sp: u32,
    tp: u32,
) {
    linked.insert((sp, tp));
    if links.contains_key(&(sp, tp)) {
        return;
    }
    if let Ok(link)=core.create_object::<pw::link::Link>("link-factory",&properties!{"link.output.port"=>sp.to_string(),"link.input.port"=>tp.to_string(),"object.linger"=>"false"}) {links.insert((sp,tp),link);}
}
