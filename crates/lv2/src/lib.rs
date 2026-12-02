//! Dynamically loaded Lilv keeps the mixer usable when LV2 is not installed.
//! Plugin UI libraries are never opened.
mod host;
#[cfg(test)]
mod compatibility_tests;
use alixer_core::Insert;
use anyhow::{Context, Result, bail};
use libloading::Library;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    ffi::{CStr, CString, OsString, c_char, c_void},
    ptr,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicU32, Ordering},
    },
};

type Ptr = *mut c_void;
const LV2: &str = "http://lv2plug.in/ns/lv2core#";
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Port {
    pub index: u32,
    pub symbol: String,
    pub name: String,
    pub input: bool,
    pub audio: bool,
    pub control: bool,
    pub optional: bool,
    pub default: f32,
    pub min: f32,
    pub max: f32,
    pub toggle: bool,
    pub integer: bool,
    pub latency: bool,
    #[serde(default)]
    pub logarithmic: bool,
    #[serde(default)]
    pub unit: String,
    #[serde(default)]
    pub choices: Vec<(f32, String)>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Plugin {
    pub uri: String,
    pub name: String,
    pub ports: Vec<Port>,
    pub required: Vec<String>,
    pub unsupported: Vec<String>,
}
impl Plugin {
    pub fn compatible(&self, channels: usize) -> bool {
        self.required.iter().all(|r| host::supported(r))
            && self.ports.iter().filter(|p| p.audio && p.input).count() == channels
            && self.ports.iter().filter(|p| p.audio && !p.input).count() == channels
    }
}

type StateFromInstanceFn = unsafe extern "C" fn(
    Ptr,
    *mut NativeInstance,
    *mut host::Map,
    *const c_char,
    *const c_char,
    *const c_char,
    *const c_char,
    Option<unsafe extern "C" fn(*const c_char, Ptr, *mut u32, *mut u32) -> *const c_void>,
    Ptr,
    u32,
    *const *const host::Feature,
) -> Ptr;
type StateSaveFn = unsafe extern "C" fn(
    Ptr,
    *mut host::Map,
    *mut host::Unmap,
    Ptr,
    *const c_char,
    *const c_char,
    *const c_char,
) -> i32;
type StateFromFileFn = unsafe extern "C" fn(Ptr, *mut host::Map, Ptr, *const c_char) -> Ptr;
type StateRestoreFn = unsafe extern "C" fn(
    Ptr,
    *mut NativeInstance,
    Option<unsafe extern "C" fn(*const c_char, Ptr, *const c_void, u32, u32)>,
    Ptr,
    u32,
    *const *const host::Feature,
);

struct LilvApi {
    world_free: unsafe extern "C" fn(Ptr),
    world_get_all_plugins: unsafe extern "C" fn(Ptr) -> Ptr,
    world_get: unsafe extern "C" fn(Ptr, Ptr, Ptr, Ptr) -> Ptr,
    new_uri: unsafe extern "C" fn(Ptr, *const c_char) -> Ptr,
    node_free: unsafe extern "C" fn(Ptr),
    node_as_uri: unsafe extern "C" fn(Ptr) -> *const c_char,
    node_as_string: unsafe extern "C" fn(Ptr) -> *const c_char,
    node_as_float: unsafe extern "C" fn(Ptr) -> f32,
    node_equals: unsafe extern "C" fn(Ptr, Ptr) -> bool,
    plugins_begin: unsafe extern "C" fn(Ptr) -> Ptr,
    plugins_is_end: unsafe extern "C" fn(Ptr, Ptr) -> bool,
    plugins_next: unsafe extern "C" fn(Ptr, Ptr) -> Ptr,
    plugins_get: unsafe extern "C" fn(Ptr, Ptr) -> Ptr,
    plugins_get_by_uri: unsafe extern "C" fn(Ptr, Ptr) -> Ptr,
    plugin_get_uri: unsafe extern "C" fn(Ptr) -> Ptr,
    plugin_get_name: unsafe extern "C" fn(Ptr) -> Ptr,
    plugin_get_num_ports: unsafe extern "C" fn(Ptr) -> u32,
    plugin_get_port_by_index: unsafe extern "C" fn(Ptr, u32) -> Ptr,
    plugin_get_required_features: unsafe extern "C" fn(Ptr) -> Ptr,
    plugin_instantiate: unsafe extern "C" fn(Ptr, f64, *const *const c_void) -> *mut NativeInstance,
    instance_free: unsafe extern "C" fn(*mut NativeInstance),
    port_is_a: unsafe extern "C" fn(Ptr, Ptr, Ptr) -> bool,
    port_has_property: unsafe extern "C" fn(Ptr, Ptr, Ptr) -> bool,
    port_get_symbol: unsafe extern "C" fn(Ptr, Ptr) -> Ptr,
    port_get_name: unsafe extern "C" fn(Ptr, Ptr) -> Ptr,
    port_get_range: unsafe extern "C" fn(Ptr, Ptr, *mut Ptr, *mut Ptr, *mut Ptr),
    port_get: unsafe extern "C" fn(Ptr, Ptr, Ptr) -> Ptr,
    port_get_scale_points: unsafe extern "C" fn(Ptr, Ptr) -> Ptr,
    scale_points_begin: unsafe extern "C" fn(Ptr) -> Ptr,
    scale_points_is_end: unsafe extern "C" fn(Ptr, Ptr) -> bool,
    scale_points_get: unsafe extern "C" fn(Ptr, Ptr) -> Ptr,
    scale_points_next: unsafe extern "C" fn(Ptr, Ptr) -> Ptr,
    scale_points_free: unsafe extern "C" fn(Ptr),
    scale_point_get_value: unsafe extern "C" fn(Ptr) -> Ptr,
    scale_point_get_label: unsafe extern "C" fn(Ptr) -> Ptr,
    nodes_begin: unsafe extern "C" fn(Ptr) -> Ptr,
    nodes_is_end: unsafe extern "C" fn(Ptr, Ptr) -> bool,
    nodes_next: unsafe extern "C" fn(Ptr, Ptr) -> Ptr,
    nodes_get: unsafe extern "C" fn(Ptr, Ptr) -> Ptr,
    nodes_free: unsafe extern "C" fn(Ptr),
    state_new_from_instance: StateFromInstanceFn,
    state_save: StateSaveFn,
    state_new_from_file: StateFromFileFn,
    state_restore: StateRestoreFn,
    state_free: unsafe extern "C" fn(Ptr),
}

impl LilvApi {
    unsafe fn load(lib: &Library) -> Result<Self> {
        macro_rules! sym {
            ($name:literal) => {
                unsafe { *lib.get($name)? }
            };
        }
        Ok(Self {
            world_free: sym!(b"lilv_world_free\0"),
            world_get_all_plugins: sym!(b"lilv_world_get_all_plugins\0"),
            world_get: sym!(b"lilv_world_get\0"),
            new_uri: sym!(b"lilv_new_uri\0"),
            node_free: sym!(b"lilv_node_free\0"),
            node_as_uri: sym!(b"lilv_node_as_uri\0"),
            node_as_string: sym!(b"lilv_node_as_string\0"),
            node_as_float: sym!(b"lilv_node_as_float\0"),
            node_equals: sym!(b"lilv_node_equals\0"),
            plugins_begin: sym!(b"lilv_plugins_begin\0"),
            plugins_is_end: sym!(b"lilv_plugins_is_end\0"),
            plugins_next: sym!(b"lilv_plugins_next\0"),
            plugins_get: sym!(b"lilv_plugins_get\0"),
            plugins_get_by_uri: sym!(b"lilv_plugins_get_by_uri\0"),
            plugin_get_uri: sym!(b"lilv_plugin_get_uri\0"),
            plugin_get_name: sym!(b"lilv_plugin_get_name\0"),
            plugin_get_num_ports: sym!(b"lilv_plugin_get_num_ports\0"),
            plugin_get_port_by_index: sym!(b"lilv_plugin_get_port_by_index\0"),
            plugin_get_required_features: sym!(b"lilv_plugin_get_required_features\0"),
            plugin_instantiate: sym!(b"lilv_plugin_instantiate\0"),
            instance_free: sym!(b"lilv_instance_free\0"),
            port_is_a: sym!(b"lilv_port_is_a\0"),
            port_has_property: sym!(b"lilv_port_has_property\0"),
            port_get_symbol: sym!(b"lilv_port_get_symbol\0"),
            port_get_name: sym!(b"lilv_port_get_name\0"),
            port_get_range: sym!(b"lilv_port_get_range\0"),
            port_get: sym!(b"lilv_port_get\0"),
            port_get_scale_points: sym!(b"lilv_port_get_scale_points\0"),
            scale_points_begin: sym!(b"lilv_scale_points_begin\0"),
            scale_points_is_end: sym!(b"lilv_scale_points_is_end\0"),
            scale_points_get: sym!(b"lilv_scale_points_get\0"),
            scale_points_next: sym!(b"lilv_scale_points_next\0"),
            scale_points_free: sym!(b"lilv_scale_points_free\0"),
            scale_point_get_value: sym!(b"lilv_scale_point_get_value\0"),
            scale_point_get_label: sym!(b"lilv_scale_point_get_label\0"),
            nodes_begin: sym!(b"lilv_nodes_begin\0"),
            nodes_is_end: sym!(b"lilv_nodes_is_end\0"),
            nodes_next: sym!(b"lilv_nodes_next\0"),
            nodes_get: sym!(b"lilv_nodes_get\0"),
            nodes_free: sym!(b"lilv_nodes_free\0"),
            state_new_from_instance: sym!(b"lilv_state_new_from_instance\0"),
            state_save: sym!(b"lilv_state_save\0"),
            state_new_from_file: sym!(b"lilv_state_new_from_file\0"),
            state_restore: sym!(b"lilv_state_restore\0"),
            state_free: sym!(b"lilv_state_free\0"),
        })
    }
}

struct UriNodes {
    audio_port: Ptr,
    control_port: Ptr,
    input_port: Ptr,
    connection_optional: Ptr,
    designation: Ptr,
    latency: Ptr,
    unit: Ptr,
    unit_symbol: Ptr,
    logarithmic: Ptr,
    toggled: Ptr,
    integer: Ptr,
}

pub struct World {
    _lib: Library,
    api: LilvApi,
    world: Ptr,
    uris: UriNodes,
}

// SAFETY: World is only accessed through Mutex<World>, serializing all Lilv calls.
unsafe impl Send for World {}

type WorldKey = (Option<OsString>, Option<OsString>, Option<OsString>);
static SHARED_WORLD: OnceLock<Mutex<Option<(WorldKey, Arc<Mutex<World>>)>>> = OnceLock::new();

fn world_key() -> WorldKey {
    (
        std::env::var_os("ALIXER_LILV_LIBRARY"),
        std::env::var_os("LIXER_LILV_LIBRARY"),
        std::env::var_os("LV2_PATH"),
    )
}

fn shared_world() -> Result<Arc<Mutex<World>>> {
    let key = world_key();
    let cache = SHARED_WORLD.get_or_init(|| Mutex::new(None));
    if let Some((cached_key, world)) = cache.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
        if *cached_key == key {
            return Ok(world.clone());
        }
    }
    let world = Arc::new(Mutex::new(World::open()?));
    *cache.lock().unwrap_or_else(|e| e.into_inner()) = Some((key, world.clone()));
    Ok(world)
}

fn invalidate_shared_world() {
    if let Some(cache) = SHARED_WORLD.get() {
        *cache.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

/// Ask glibc to return freed arena pages to the OS after large temporary
/// scans (such as walking hundreds of LV2 manifests/TTLs).
fn trim_heap() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    unsafe {
        unsafe extern "C" {
            fn malloc_trim(pad: libc::size_t) -> libc::c_int;
        }
        malloc_trim(0);
    }
}

impl World {
    pub fn open() -> Result<Self> {
        // SAFETY: all symbols and argument layouts below follow Lilv's public C ABI.
        unsafe {
            let lib = Library::new(
                std::env::var("ALIXER_LILV_LIBRARY")
                    .or_else(|_| std::env::var("LIXER_LILV_LIBRARY"))
                    .unwrap_or_else(|_| "liblilv-0.so.0".into()),
            )
            .context("LV2 unavailable: install Lilv (liblilv-0.so.0)")?;
            let new = *lib.get::<unsafe extern "C" fn() -> Ptr>(b"lilv_world_new\0")?;
            let load_all = *lib.get::<unsafe extern "C" fn(Ptr)>(b"lilv_world_load_all\0")?;
            let api = LilvApi::load(&lib)?;
            let world = new();
            if world.is_null() {
                bail!("Lilv could not create a world");
            }
            load_all(world);
            let uri = |s: &str| {
                let c = CString::new(s).expect("static URI");
                (api.new_uri)(world, c.as_ptr())
            };
            let uris = UriNodes {
                audio_port: uri(&format!("{LV2}AudioPort")),
                control_port: uri(&format!("{LV2}ControlPort")),
                input_port: uri(&format!("{LV2}InputPort")),
                connection_optional: uri(&format!("{LV2}connectionOptional")),
                designation: uri(&format!("{LV2}designation")),
                latency: uri(&format!("{LV2}latency")),
                unit: uri("http://lv2plug.in/ns/extensions/units#unit"),
                unit_symbol: uri("http://lv2plug.in/ns/extensions/units#symbol"),
                logarithmic: uri("http://lv2plug.in/ns/ext/port-props#logarithmic"),
                toggled: uri(&format!("{LV2}toggled")),
                integer: uri(&format!("{LV2}integer")),
            };
            Ok(Self {
                _lib: lib,
                api,
                world,
                uris,
            })
        }
    }
    unsafe fn text(&self, node: Ptr, uri: bool) -> String {
        if node.is_null() {
            return String::new();
        }
        let s = unsafe {
            if uri {
                (self.api.node_as_uri)(node)
            } else {
                (self.api.node_as_string)(node)
            }
        };
        if s.is_null() {
            String::new()
        } else {
            unsafe { CStr::from_ptr(s) }.to_string_lossy().into_owned()
        }
    }
    unsafe fn control_metadata(&self, plugin: Ptr, port: Ptr) -> (String, Vec<(f32, String)>) {
        unsafe {
            let unit = (self.api.port_get)(plugin, port, self.uris.unit);
            let mut unit_name = String::new();
            if !unit.is_null() {
                let value =
                    (self.api.world_get)(self.world, unit, self.uris.unit_symbol, ptr::null_mut());
                unit_name = self.text(value, false);
                (self.api.node_free)(value);
                (self.api.node_free)(unit);
            }
            let points = (self.api.port_get_scale_points)(plugin, port);
            let mut choices = vec![];
            if !points.is_null() {
                let mut it = (self.api.scale_points_begin)(points);
                while !(self.api.scale_points_is_end)(points, it) {
                    let point = (self.api.scale_points_get)(points, it);
                    let value = (self.api.scale_point_get_value)(point);
                    let label = (self.api.scale_point_get_label)(point);
                    choices.push(((self.api.node_as_float)(value), self.text(label, false)));
                    it = (self.api.scale_points_next)(points, it);
                }
                (self.api.scale_points_free)(points);
            }
            choices.sort_by(|a, b| a.0.total_cmp(&b.0));
            (unit_name, choices)
        }
    }
    pub fn plugins(&self) -> Result<Vec<Plugin>> {
        unsafe {
            let plugins = (self.api.world_get_all_plugins)(self.world);
            let mut it = (self.api.plugins_begin)(plugins);
            let mut result = vec![];
            while !(self.api.plugins_is_end)(plugins, it) {
                result.push(self.describe((self.api.plugins_get)(plugins, it)));
                it = (self.api.plugins_next)(plugins, it);
            }
            result.sort_by(|a, b| a.name.cmp(&b.name));
            Ok(result)
        }
    }
    /// Describe only the requested plugin URIs without triggering Lilv's lazy
    /// `.ttl` parsing for unrelated bundles. Unknown URIs are skipped.
    pub fn plugins_by_uris<I, S>(&self, uris: I) -> Result<Vec<Plugin>>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        unsafe {
            let plugins = (self.api.world_get_all_plugins)(self.world);
            let mut seen = std::collections::BTreeSet::new();
            let mut result = vec![];
            for uri in uris {
                let uri = uri.as_ref();
                if !seen.insert(uri.to_owned()) {
                    continue;
                }
                let Ok(c_uri) = CString::new(uri) else {
                    continue;
                };
                let node = (self.api.new_uri)(self.world, c_uri.as_ptr());
                let plugin = (self.api.plugins_get_by_uri)(plugins, node);
                (self.api.node_free)(node);
                if !plugin.is_null() {
                    result.push(self.describe(plugin));
                }
            }
            result.sort_by(|a, b| a.name.cmp(&b.name));
            Ok(result)
        }
    }
    unsafe fn find(&self, uri: &str) -> Result<Ptr> {
        unsafe {
            let plugins = (self.api.world_get_all_plugins)(self.world);
            let c_uri = CString::new(uri)?;
            let node = (self.api.new_uri)(self.world, c_uri.as_ptr());
            let plugin = (self.api.plugins_get_by_uri)(plugins, node);
            (self.api.node_free)(node);
            if plugin.is_null() {
                bail!("Plugin is not installed");
            }
            Ok(plugin)
        }
    }
    unsafe fn describe(&self, plugin: Ptr) -> Plugin {
        unsafe {
            let uri = self.text((self.api.plugin_get_uri)(plugin), true);
            let node = (self.api.plugin_get_name)(plugin);
            let name = self.text(node, false);
            (self.api.node_free)(node);
            let count = (self.api.plugin_get_num_ports)(plugin);
            let mut ports = Vec::with_capacity(count as usize);
            let mut unsupported = vec![];
            for index in 0..count {
                let port = (self.api.plugin_get_port_by_index)(plugin, index);
                let audio = (self.api.port_is_a)(plugin, port, self.uris.audio_port);
                let control = (self.api.port_is_a)(plugin, port, self.uris.control_port);
                let optional =
                    (self.api.port_has_property)(plugin, port, self.uris.connection_optional);
                let input = (self.api.port_is_a)(plugin, port, self.uris.input_port);
                let symbol = self.text((self.api.port_get_symbol)(plugin, port), false);
                let node = (self.api.port_get_name)(plugin, port);
                let port_name = self.text(node, false);
                (self.api.node_free)(node);
                if !audio && !control && !optional {
                    unsupported.push(format!(
                        "Unsupported port type: {port_name} ({symbol}, index {index})"
                    ));
                }
                let (mut default, mut min, mut max) =
                    (ptr::null_mut(), ptr::null_mut(), ptr::null_mut());
                (self.api.port_get_range)(plugin, port, &mut default, &mut min, &mut max);
                let number = |n: Ptr, fallback: f32| -> f32 {
                    if n.is_null() {
                        fallback
                    } else {
                        (self.api.node_as_float)(n)
                    }
                };
                let (d, lo, hi) = (number(default, 0.0), number(min, 0.0), number(max, 1.0));
                for n in [default, min, max] {
                    (self.api.node_free)(n);
                }
                let latency = if control {
                    let value = (self.api.port_get)(plugin, port, self.uris.designation);
                    let is_latency =
                        !value.is_null() && (self.api.node_equals)(value, self.uris.latency);
                    (self.api.node_free)(value);
                    is_latency
                } else {
                    false
                };
                let (unit, choices) = if control {
                    self.control_metadata(plugin, port)
                } else {
                    Default::default()
                };
                let logarithmic =
                    control && (self.api.port_has_property)(plugin, port, self.uris.logarithmic);
                let toggle =
                    control && (self.api.port_has_property)(plugin, port, self.uris.toggled);
                let integer =
                    control && (self.api.port_has_property)(plugin, port, self.uris.integer);
                ports.push(Port {
                    unit,
                    choices,
                    logarithmic,
                    index,
                    symbol,
                    name: port_name,
                    input,
                    audio,
                    control,
                    optional,
                    default: d,
                    min: lo,
                    max: hi,
                    toggle,
                    integer,
                    latency,
                });
            }
            let nodes = (self.api.plugin_get_required_features)(plugin);
            let mut required = unsupported;
            if !nodes.is_null() {
                let mut it = (self.api.nodes_begin)(nodes);
                while !(self.api.nodes_is_end)(nodes, it) {
                    required.push(self.text((self.api.nodes_get)(nodes, it), true));
                    it = (self.api.nodes_next)(nodes, it);
                }
                (self.api.nodes_free)(nodes);
            }
            let unsupported = required
                .iter()
                .filter(|r| !host::supported(r))
                .cloned()
                .collect();
            Plugin {
                uri,
                name,
                ports,
                required,
                unsupported,
            }
        }
    }
}
impl Drop for World {
    fn drop(&mut self) {
        unsafe {
            for node in [
                self.uris.audio_port,
                self.uris.control_port,
                self.uris.input_port,
                self.uris.connection_optional,
                self.uris.designation,
                self.uris.latency,
                self.uris.unit,
                self.uris.unit_symbol,
                self.uris.logarithmic,
                self.uris.toggled,
                self.uris.integer,
            ] {
                (self.api.node_free)(node);
            }
            (self.api.world_free)(self.world);
        }
    }
}
#[repr(C)]
struct Descriptor {
    uri: *const c_char,
    instantiate: unsafe extern "C" fn(*const Descriptor, f64, *const c_char, *const Ptr) -> Ptr,
    connect: unsafe extern "C" fn(Ptr, u32, Ptr),
    activate: Option<unsafe extern "C" fn(Ptr)>,
    run: unsafe extern "C" fn(Ptr, u32),
    deactivate: Option<unsafe extern "C" fn(Ptr)>,
    cleanup: unsafe extern "C" fn(Ptr),
    extension: Option<unsafe extern "C" fn(*const c_char) -> *const c_void>,
}
#[repr(C)]
struct NativeInstance {
    descriptor: *const Descriptor,
    handle: Ptr,
    pimpl: Ptr,
}
pub struct Instance {
    pub id: alixer_core::Id,
    host: Box<host::Host>,
    plugin_ptr: Ptr,
    world: Arc<Mutex<World>>,
    raw: *mut NativeInstance,
    pub plugin: Plugin,
    buffers: Vec<Vec<f32>>,
    controls: Vec<f32>,
    audio_inputs: Vec<usize>,
    audio_outputs: Vec<usize>,
    input_controls: Vec<(usize, Arc<AtomicU32>)>,
    output_meters: Vec<(usize, Arc<AtomicU32>)>,
    latency_ports: Vec<usize>,
    pub parameters: BTreeMap<String, Arc<AtomicU32>>,
    pub meters: BTreeMap<String, Arc<AtomicU32>>,
}
impl Instance {
    pub fn new(insert: &Insert, channels: usize, rate: f64, max_frames: usize) -> Result<Self> {
        let world_arc = shared_world()?;
        let world = world_arc.lock().unwrap_or_else(|e| e.into_inner());
        unsafe {
            let plugin = world.find(&insert.uri)?;
            let info = world.describe(plugin);
            check_compatible(&info, channels)?;
            let host = host::Host::new(rate, max_frames);
            let raw = (world.api.plugin_instantiate)(plugin, rate, host.pointers().cast());
            if raw.is_null() {
                bail!("Plugin instantiation failed");
            }
            let audio_count = info.ports.iter().filter(|p| p.audio).count();
            let mut this = Self {
                id: insert.id,
                host,
                plugin_ptr: plugin,
                world: world_arc.clone(),
                raw,
                controls: vec![0.0; info.ports.len()],
                buffers: (0..audio_count).map(|_| vec![0.0; max_frames]).collect(),
                audio_inputs: Vec::with_capacity(channels),
                audio_outputs: Vec::with_capacity(channels),
                input_controls: Vec::new(),
                output_meters: Vec::new(),
                latency_ports: Vec::new(),
                parameters: BTreeMap::new(),
                meters: BTreeMap::new(),
                plugin: info,
            };
            let mut audio_slot = 0usize;
            for port in &this.plugin.ports {
                let i = port.index as usize;
                let location = if port.audio {
                    let slot = audio_slot;
                    audio_slot += 1;
                    if port.input {
                        this.audio_inputs.push(slot);
                    } else {
                        this.audio_outputs.push(slot);
                    }
                    this.buffers[slot].as_mut_ptr()
                } else if port.control {
                    let value = insert
                        .controls
                        .get(&port.symbol)
                        .copied()
                        .unwrap_or(port.default)
                        .clamp(port.min, port.max);
                    this.controls[i] = value;
                    if port.input {
                        let atomic = Arc::new(AtomicU32::new(value.to_bits()));
                        this.input_controls.push((i, atomic.clone()));
                        this.parameters.insert(port.symbol.clone(), atomic);
                    }
                    if !port.input && !port.latency {
                        let atomic = Arc::new(AtomicU32::new(value.to_bits()));
                        this.output_meters.push((i, atomic.clone()));
                        this.meters.insert(port.symbol.clone(), atomic);
                    }
                    if port.latency {
                        this.latency_ports.push(i);
                    }
                    &mut this.controls[i]
                } else {
                    // LV2 requires explicitly connecting unsupported optional
                    // ports to NULL, never to an undersized control buffer.
                    ptr::null_mut()
                };
                ((*(*raw).descriptor).connect)((*raw).handle, port.index, location.cast());
            }
            if let Some(path) = &insert.state {
                this.restore_state_locked(&world, std::path::Path::new(path))?;
            }
            let worker = (*(*raw).descriptor)
                .extension
                .map(|extension| extension(c"http://lv2plug.in/ns/ext/worker#interface".as_ptr()))
                .unwrap_or(std::ptr::null());
            this.host.start_worker((*raw).handle, worker.cast());
            if let Some(activate) = (*(*raw).descriptor).activate {
                activate((*raw).handle);
            }
            drop(world);
            Ok(this)
        }
    }
    pub fn run(&mut self, channels: &mut [Vec<f32>], frames: usize) {
        for (input, &slot) in self.audio_inputs.iter().enumerate() {
            self.buffers[slot][..frames].copy_from_slice(&channels[input][..frames]);
        }
        for (i, value) in &self.input_controls {
            self.controls[*i] = f32::from_bits(value.load(Ordering::Relaxed));
        }
        self.host.responses();
        // SAFETY: instance and all connected buffers remain valid; only the audio thread calls run.
        unsafe {
            ((*(*self.raw).descriptor).run)((*self.raw).handle, frames as u32);
        }
        self.host.end_run();
        for (i, meter) in &self.output_meters {
            let value = self.controls[*i];
            meter.store(
                if value.is_finite() {
                    value.to_bits()
                } else {
                    0.0_f32.to_bits()
                },
                Ordering::Relaxed,
            );
        }
        for (output, &slot) in self.audio_outputs.iter().enumerate() {
            channels[output][..frames].copy_from_slice(&self.buffers[slot][..frames]);
        }
    }
    pub fn latency(&self) -> usize {
        self.latency_ports
            .iter()
            .map(|&i| self.controls[i].max(0.0) as usize)
            .max()
            .unwrap_or(0)
    }
}
impl Drop for Instance {
    fn drop(&mut self) {
        self.host.stop();
        unsafe {
            if let Some(deactivate) = (*(*self.raw).descriptor).deactivate {
                deactivate((*self.raw).handle);
            }
            let world = self.world.lock().unwrap_or_else(|e| e.into_inner());
            (world.api.instance_free)(self.raw);
        }
    }
}
pub fn catalog() -> Result<Vec<Plugin>> {
    // Scan in a short-lived World so Lilv's lazily-parsed RDF graph for
    // hundreds of unused plugins is not retained in SHARED_WORLD, while still
    // invalidating the shared cache so newly installed plugins can be loaded.
    invalidate_shared_world();
    let result = {
        let world = World::open()?;
        world.plugins()
    };
    trim_heap();
    result
}
/// Scan only the specified LV2 plugin URIs in a short-lived World so unused
/// plugin bundles never have their `.ttl` files parsed into RAM.
pub fn catalog_for_uris<I, S>(uris: I) -> Result<Vec<Plugin>>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    // Invalidate SHARED_WORLD so newly installed plugins discovered during an
    // explicit catalog refresh can be validated and instantiated immediately.
    invalidate_shared_world();
    let world = World::open()?;
    world.plugins_by_uris(uris)
}
pub fn validate(insert: &Insert, channels: usize) -> Result<Plugin> {
    let world = shared_world()?;
    let world = world.lock().unwrap_or_else(|e| e.into_inner());
    let p = unsafe { world.describe(world.find(&insert.uri)?) };
    check_compatible(&p, channels)?;
    Ok(p)
}
fn check_compatible(plugin: &Plugin, channels: usize) -> Result<()> {
    let unsupported: Vec<_> = plugin
        .required
        .iter()
        .filter(|r| !host::supported(r))
        .map(String::as_str)
        .collect();
    if !unsupported.is_empty() {
        bail!(
            "{} is not supported by this LV2 host: {}",
            plugin.name,
            unsupported.join("; ")
        );
    }
    if !plugin.compatible(channels) {
        let inputs = plugin.ports.iter().filter(|p| p.audio && p.input).count();
        let outputs = plugin.ports.iter().filter(|p| p.audio && !p.input).count();
        bail!(
            "{} has {inputs} audio inputs and {outputs} outputs; this strip requires {channels} of each",
            plugin.name
        );
    }
    Ok(())
}

impl Instance {
    /// The caller must have stopped processing this instance before checkpointing.
    pub fn save_state(&mut self, dir: &std::path::Path) -> Result<String> {
        self.host.stop();
        self.host.responses();
        std::fs::create_dir_all(dir)?;
        let directory = CString::new(dir.as_os_str().as_encoded_bytes())?;
        let world = self.world.lock().unwrap_or_else(|e| e.into_inner());
        unsafe {
            let state = (world.api.state_new_from_instance)(
                self.plugin_ptr,
                self.raw,
                &mut self.host.map,
                ptr::null(),
                directory.as_ptr(),
                ptr::null(),
                directory.as_ptr(),
                None,
                ptr::null_mut(),
                3,
                self.host.pointers(),
            );
            if state.is_null() {
                bail!("Could not capture LV2 state");
            }
            let result = (world.api.state_save)(
                world.world,
                &mut self.host.map,
                &mut self.host.unmap,
                state,
                ptr::null(),
                directory.as_ptr(),
                c"state.ttl".as_ptr(),
            );
            (world.api.state_free)(state);
            if result != 0 {
                bail!("LV2 state save failed: {result}");
            }
        }
        Ok(dir.join("state.ttl").to_string_lossy().into_owned())
    }
    fn restore_state_locked(&mut self, world: &World, path: &std::path::Path) -> Result<()> {
        let path = CString::new(path.as_os_str().as_encoded_bytes())?;
        unsafe {
            let state = (world.api.state_new_from_file)(
                world.world,
                &mut self.host.map,
                ptr::null_mut(),
                path.as_ptr(),
            );
            if state.is_null() {
                bail!("Could not load LV2 state");
            }
            (world.api.state_restore)(
                state,
                self.raw,
                None,
                ptr::null_mut(),
                0,
                self.host.pointers(),
            );
            (world.api.state_free)(state);
        }
        Ok(())
    }
}
