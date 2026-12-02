use std::path::Path;
use std::sync::{Arc, Mutex};

use tracing::{error, info, warn};
use wasmtime::*;

use crate::hooks::{HookContext, HookEvent};
use crate::lua_plugin::{ActionQueue, PluginAction};

/// A single loaded WASM plugin.
pub struct WasmPlugin {
    pub name: String,
    store: Store<PluginState>,
    instance: Instance,
    /// WASM plugins respond to all hooks via a single `on_hook` export.
    /// We track which hooks exist based on the exports available.
    pub has_on_hook: bool,
    pub has_on_load: bool,
}

/// Per-call CPU budget for an untrusted WASM plugin. Refilled before each
/// `on_load`/`on_hook` invocation so one call can't loop forever, but a single
/// call gets a generous allowance for legitimate work.
const PLUGIN_FUEL_BUDGET: u64 = 1_000_000_000;
/// Hard cap on a plugin's linear memory (64 MiB) to prevent OOM of the host.
const PLUGIN_MEMORY_LIMIT: usize = 64 * 1024 * 1024;

/// Host state accessible from WASM host functions.
struct PluginState {
    /// Memory exported by the WASM module.
    memory: Option<Memory>,
    /// Pending actions from this plugin.
    actions: Arc<Mutex<ActionQueue>>,
    /// Resource limits (memory/table growth) enforced by the store.
    limits: StoreLimits,
}

impl WasmPlugin {
    /// Load a WASM plugin from a `.wasm` file.
    pub fn load(path: &Path) -> Result<Self, String> {
        let name = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("unknown")
            .to_string();

        let wasm_bytes = std::fs::read(path)
            .map_err(|e| format!("failed to read {}: {e}", path.display()))?;

        Self::load_from_bytes(&name, &wasm_bytes)
    }

    /// Load a WASM plugin from raw bytes.
    pub fn load_from_bytes(name: &str, wasm_bytes: &[u8]) -> Result<Self, String> {
        // Untrusted plugins: bound CPU with fuel and memory with a store limiter.
        let mut config = Config::new();
        config.consume_fuel(true);
        let engine = Engine::new(&config)
            .map_err(|e| format!("failed to configure WASM engine for '{name}': {e}"))?;
        let module = Module::new(&engine, wasm_bytes)
            .map_err(|e| format!("failed to compile WASM module '{name}': {e}"))?;

        let actions: Arc<Mutex<ActionQueue>> = Arc::new(Mutex::new(ActionQueue::default()));

        let mut store = Store::new(
            &engine,
            PluginState {
                memory: None,
                actions: Arc::clone(&actions),
                limits: StoreLimitsBuilder::new()
                    .memory_size(PLUGIN_MEMORY_LIMIT)
                    .build(),
            },
        );
        store.limiter(|state| &mut state.limits);
        store
            .set_fuel(PLUGIN_FUEL_BUDGET)
            .map_err(|e| format!("failed to set WASM fuel for '{name}': {e}"))?;

        let mut linker = Linker::new(&engine);

        // Host function: vtx_log(ptr, len)
        linker
            .func_wrap("env", "vtx_log", |mut caller: Caller<'_, PluginState>, ptr: i32, len: i32| {
                let msg = read_wasm_string(&mut caller, ptr, len);
                info!(target: "vtx_plugin_wasm", "{msg}");
            })
            .map_err(|e| format!("linker error: {e}"))?;

        // Host function: vtx_send_keys(pane_id, ptr, len)
        linker
            .func_wrap(
                "env",
                "vtx_send_keys",
                |mut caller: Caller<'_, PluginState>, pane_id: i32, ptr: i32, len: i32| {
                    let data = read_wasm_bytes(&mut caller, ptr, len);
                    caller
                        .data()
                        .actions
                        .lock()
                        .unwrap()
                        .push(PluginAction::SendKeys {
                            pane_id: pane_id as u32,
                            data,
                        });
                },
            )
            .map_err(|e| format!("linker error: {e}"))?;

        // Host function: vtx_split(horizontal)
        linker
            .func_wrap(
                "env",
                "vtx_split",
                |caller: Caller<'_, PluginState>, horizontal: i32| {
                    caller
                        .data()
                        .actions
                        .lock()
                        .unwrap()
                        .push(PluginAction::Split {
                            horizontal: horizontal != 0,
                        });
                },
            )
            .map_err(|e| format!("linker error: {e}"))?;

        // Host function: vtx_notify(ptr, len)
        linker
            .func_wrap(
                "env",
                "vtx_notify",
                |mut caller: Caller<'_, PluginState>, ptr: i32, len: i32| {
                    let message = read_wasm_string(&mut caller, ptr, len);
                    caller
                        .data()
                        .actions
                        .lock()
                        .unwrap()
                        .push(PluginAction::Notify { message });
                },
            )
            .map_err(|e| format!("linker error: {e}"))?;

        // Host function: vtx_new_window(ptr, len) — name string (empty = no name)
        linker
            .func_wrap(
                "env",
                "vtx_new_window",
                |mut caller: Caller<'_, PluginState>, ptr: i32, len: i32| {
                    let name = if len > 0 {
                        Some(read_wasm_string(&mut caller, ptr, len))
                    } else {
                        None
                    };
                    caller
                        .data()
                        .actions
                        .lock()
                        .unwrap()
                        .push(PluginAction::NewWindow { name });
                },
            )
            .map_err(|e| format!("linker error: {e}"))?;

        // Host function: vtx_run_command(ptr, len) — command string
        linker
            .func_wrap(
                "env",
                "vtx_run_command",
                |mut caller: Caller<'_, PluginState>, ptr: i32, len: i32| {
                    let command = read_wasm_string(&mut caller, ptr, len);
                    caller
                        .data()
                        .actions
                        .lock()
                        .unwrap()
                        .push(PluginAction::RunCommand { command });
                },
            )
            .map_err(|e| format!("linker error: {e}"))?;

        // Submit a vtx command; execution is deferred until the hook returns.
        linker.func_wrap("env", "vtx_command", |mut caller: Caller<'_, PluginState>, ptr: i32, len: i32| -> i32 {
            let line = read_wasm_string(&mut caller, ptr, len);
            if line.trim().is_empty() || vtx_core::command::parse(&line).is_err() { return -1; }
            let action = PluginAction::VtxCommand { line, reply: None };
            if caller.data().actions.lock().unwrap().try_push(action) { 0 } else { -1 }
        }).map_err(|e| format!("linker error: {e}"))?;

        // Host function: vtx_set_layout(ptr, len) — preset name string
        linker
            .func_wrap(
                "env",
                "vtx_set_layout",
                |mut caller: Caller<'_, PluginState>, ptr: i32, len: i32| {
                    let preset = read_wasm_string(&mut caller, ptr, len);
                    caller
                        .data()
                        .actions
                        .lock()
                        .unwrap()
                        .push(PluginAction::SetLayout { preset });
                },
            )
            .map_err(|e| format!("linker error: {e}"))?;

        // Host function: vtx_rename_window(ptr, len) — name string
        linker
            .func_wrap(
                "env",
                "vtx_rename_window",
                |mut caller: Caller<'_, PluginState>, ptr: i32, len: i32| {
                    let name = read_wasm_string(&mut caller, ptr, len);
                    caller
                        .data()
                        .actions
                        .lock()
                        .unwrap()
                        .push(PluginAction::RenameWindow { name });
                },
            )
            .map_err(|e| format!("linker error: {e}"))?;

        // Host function: vtx_zoom()
        linker
            .func_wrap(
                "env",
                "vtx_zoom",
                |caller: Caller<'_, PluginState>| {
                    caller
                        .data()
                        .actions
                        .lock()
                        .unwrap()
                        .push(PluginAction::ZoomPane);
                },
            )
            .map_err(|e| format!("linker error: {e}"))?;

        // Host function: vtx_select_window(index)
        linker
            .func_wrap(
                "env",
                "vtx_select_window",
                |caller: Caller<'_, PluginState>, index: i32| {
                    caller
                        .data()
                        .actions
                        .lock()
                        .unwrap()
                        .push(PluginAction::SelectWindow {
                            index: index as usize,
                        });
                },
            )
            .map_err(|e| format!("linker error: {e}"))?;

        // Host function: vtx_kill_pane()
        linker
            .func_wrap(
                "env",
                "vtx_kill_pane",
                |caller: Caller<'_, PluginState>| {
                    caller
                        .data()
                        .actions
                        .lock()
                        .unwrap()
                        .push(PluginAction::KillPane);
                },
            )
            .map_err(|e| format!("linker error: {e}"))?;

        // Host function: vtx_popup(ptr, len) — command string (empty = no command)
        linker
            .func_wrap(
                "env",
                "vtx_popup",
                |mut caller: Caller<'_, PluginState>, ptr: i32, len: i32| {
                    let command = if len > 0 {
                        Some(read_wasm_string(&mut caller, ptr, len))
                    } else {
                        None
                    };
                    caller
                        .data()
                        .actions
                        .lock()
                        .unwrap()
                        .push(PluginAction::Popup { command });
                },
            )
            .map_err(|e| format!("linker error: {e}"))?;

        let instance = linker
            .instantiate(&mut store, &module)
            .map_err(|e| format!("failed to instantiate WASM module '{name}': {e}"))?;

        // Grab the exported memory.
        if let Some(memory) = instance.get_memory(&mut store, "memory") {
            store.data_mut().memory = Some(memory);
        }

        let has_on_load = instance.get_typed_func::<(), ()>(&mut store, "on_load").is_ok();
        let has_on_hook = instance
            .get_typed_func::<(i32, i32, i32, i32), ()>(&mut store, "on_hook")
            .is_ok();

        let mut plugin = Self {
            name: name.to_string(),
            store,
            instance,
            has_on_hook,
            has_on_load,
        };

        // Call on_load if exported.
        if plugin.has_on_load {
            plugin.call_on_load();
        }

        Ok(plugin)
    }

    /// Call the plugin's `on_load` export.
    fn call_on_load(&mut self) {
        let _ = self.store.set_fuel(PLUGIN_FUEL_BUDGET);
        let func = match self.instance.get_typed_func::<(), ()>(&mut self.store, "on_load") {
            Ok(f) => f,
            Err(_) => return,
        };
        if let Err(e) = func.call(&mut self.store, ()) {
            error!(plugin = %self.name, "on_load error: {e}");
        }
    }

    /// Dispatch a hook event to this WASM plugin.
    pub fn dispatch_hook(&mut self, event: HookEvent, ctx: &HookContext) -> Vec<PluginAction> {
        if !self.has_on_hook {
            return Vec::new();
        }

        // Refill the per-call CPU budget so a runaway hook traps instead of
        // hanging the server, while legitimate hooks get a full allowance.
        let _ = self.store.set_fuel(PLUGIN_FUEL_BUDGET);

        self.store.data().actions.lock().unwrap().clear();

        let hook_name = event.as_str();
        let ctx_json = serde_json::to_string(ctx).unwrap_or_default();

        // Write hook_name and ctx_json into WASM memory via an allocator,
        // or if the module doesn't export an allocator, we skip.
        let alloc = match self
            .instance
            .get_typed_func::<i32, i32>(&mut self.store, "alloc")
        {
            Ok(f) => f,
            Err(_) => {
                warn!(plugin = %self.name, "WASM plugin has on_hook but no alloc export; skipping");
                return Vec::new();
            }
        };

        let result: Result<(), String> = (|| {
            let hook_name_ptr = self.write_to_wasm(&alloc, hook_name.as_bytes())?;
            let ctx_ptr = self.write_to_wasm(&alloc, ctx_json.as_bytes())?;

            let on_hook = self
                .instance
                .get_typed_func::<(i32, i32, i32, i32), ()>(&mut self.store, "on_hook")
                .map_err(|e| format!("get on_hook: {e}"))?;

            on_hook
                .call(
                    &mut self.store,
                    (
                        hook_name_ptr,
                        hook_name.len() as i32,
                        ctx_ptr,
                        ctx_json.len() as i32,
                    ),
                )
                .map_err(|e| format!("on_hook call: {e}"))?;

            Ok(())
        })();

        if let Err(e) = result {
            error!(plugin = %self.name, "dispatch_hook error: {e}");
        }

        self.drain_actions()
    }

    /// Write bytes into WASM memory using the plugin's alloc function.
    fn write_to_wasm(
        &mut self,
        alloc: &TypedFunc<i32, i32>,
        data: &[u8],
    ) -> Result<i32, String> {
        let ptr = alloc
            .call(&mut self.store, data.len() as i32)
            .map_err(|e| format!("alloc({}) failed: {e}", data.len()))?;

        let memory = self
            .store
            .data()
            .memory
            .ok_or("no exported memory")?;

        let mem_data = memory.data_mut(&mut self.store);
        let (start, end) = wasm_bounds(mem_data.len(), ptr, data.len() as i32)
            .ok_or("write out of bounds")?;
        mem_data[start..end].copy_from_slice(data);
        Ok(ptr)
    }

    /// Drain pending actions.
    fn drain_actions(&self) -> Vec<PluginAction> {
        self.store.data().actions.lock().unwrap().take()
    }
}

/// Read a UTF-8 string from WASM memory.
fn read_wasm_string(caller: &mut Caller<'_, PluginState>, ptr: i32, len: i32) -> String {
    let bytes = read_wasm_bytes(caller, ptr, len);
    String::from_utf8_lossy(&bytes).into_owned()
}

/// Validate a plugin-supplied (ptr, len) against the size of WASM linear
/// memory. Returns the `[start, end)` byte range, or `None` for negative
/// values, additions that overflow, or spans past the end of memory.
fn wasm_bounds(mem_len: usize, ptr: i32, len: i32) -> Option<(usize, usize)> {
    if ptr < 0 || len < 0 {
        return None;
    }
    let start = ptr as usize;
    let end = start.checked_add(len as usize)?;
    if end > mem_len {
        return None;
    }
    Some((start, end))
}

/// Read raw bytes from WASM memory.
fn read_wasm_bytes(caller: &mut Caller<'_, PluginState>, ptr: i32, len: i32) -> Vec<u8> {
    let memory = match caller.data().memory {
        Some(m) => m,
        None => return Vec::new(),
    };
    let data = memory.data(caller);
    match wasm_bounds(data.len(), ptr, len) {
        Some((start, end)) => data[start..end].to_vec(),
        None => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// C5: WASM plugins are untrusted, so the engine must bound their CPU via
    /// fuel. `get_fuel` errors unless `consume_fuel` is enabled, and the store
    /// must start with a positive budget.
    #[test]
    fn wasm_runtime_enables_a_fuel_budget() {
        let plugin = WasmPlugin::load_from_bytes("probe", b"(module)")
            .expect("empty module should load");
        let fuel = plugin
            .store
            .get_fuel()
            .expect("fuel consumption must be enabled on the engine");
        assert!(fuel > 0, "a positive fuel budget must be set, got {fuel}");
    }

    /// H7: bounds-checking of plugin-controlled (ptr, len) must reject negative
    /// values, out-of-range spans, and additions that overflow, rather than
    /// panicking and unwinding out of a host call.
    #[test]
    fn wasm_bounds_rejects_negative_oob_and_overflow() {
        assert_eq!(wasm_bounds(4, 1, 2), Some((1, 3)));
        assert_eq!(wasm_bounds(4, 0, 4), Some((0, 4)));
        assert_eq!(wasm_bounds(4, -1, 2), None);
        assert_eq!(wasm_bounds(4, 0, -1), None);
        assert_eq!(wasm_bounds(4, 3, 10), None);
        assert_eq!(wasm_bounds(4, i32::MAX, i32::MAX), None);
    }
}
