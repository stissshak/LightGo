//! Editor plugins (API v0, unstable): a game adds its own panels, menu items, inspector
//! widgets and viewport drawings to the editor.
//!
//! ```ignore
//! use lg_editor::{EditorPlugin, GameEditorExt, PluginCx};
//!
//! struct Hello;
//! impl EditorPlugin for Hello {
//!     fn name(&self) -> &str { "Hello" }
//!     // A tab next to Console / Assets / Prefabs.
//!     fn has_panel(&self) -> bool { true }
//!     fn panel_ui(&mut self, ui: &mut egui::Ui, cx: &mut PluginCx<'_>) {
//!         ui.label(format!("{} entities selected", cx.selection.len()));
//!     }
//! }
//!
//! lg_editor::run(arena::game().with_editor_plugin(Hello), args)
//! ```
//!
//! ## Why it is wired like this
//!
//! - **Registered on the `Game`** like gameplay plugins, so one `Game` value describes the
//!   whole project. But `lg_game::Game` is headless (the server uses it) and must not
//!   know egui. So the `Game` keeps editor plugins *type-erased*
//!   (`Game::editor_extensions: Vec<Arc<dyn Any + Send + Sync>>`) and only this crate
//!   knows what is inside: [`GameEditorExt::with_editor_plugin`] wraps the plugin in a
//!   [`PluginSlot`], [`installed_plugins`] downcasts the slots back. A server built from
//!   the same `Game` never links egui (`apps/server/tests/headless_deps.rs` checks).
//! - **Plugins never touch the World directly.** They read it (`cx.world`) and *request*
//!   changes: [`PluginCx::run`] queues a `lg_command::Command`, which the editor executes
//!   through the document's undo history after the plugin returns. So a plugin's edit is
//!   undoable, marks the scene dirty, shows in the console, and is the same thing the LLM
//!   (MCP) could do. Selection / camera focus are requests too.
//! - **`&mut self` + a `Mutex`.** egui is immediate mode: the plugin is simply called
//!   every frame with a `Ui` to draw into, and may keep its own state in `self` (a search
//!   string, a toggle). The `Mutex` makes the slot shareable (`Send + Sync`, like the
//!   rest of `Game`); only the editor's UI thread ever locks it, so it never waits.
//!
//! Hooks (all optional, default = nothing):
//!
//! | hook | where | called |
//! |------|-------|--------|
//! | [`EditorPlugin::panel_ui`] | a bottom tab named after the plugin | while the tab is open |
//! | [`EditorPlugin::menu_ui`] | a "Plugins" menu, one submenu per plugin | while open |
//! | [`EditorPlugin::inspector_components`] + [`EditorPlugin::inspector_ui`] | the inspector, under the component's fields | when the one selected entity has the component |
//! | [`EditorPlugin::viewport_ui`] | the 3D viewport, over the scene | every frame (edit mode) |
//!
//! "v0" means: this will change. Keep plugins small and expect to adapt them.

use std::sync::{Arc, Mutex};

use egui::Pos2;
use lg_command::Command;
use lg_ecs::World;
use lg_math::Vec3;

/// What a plugin gets each call: the scene (read only), the selection, and request
/// queues the editor carries out afterwards.
pub struct PluginCx<'a> {
    /// The edited scene (the prefab's own world while a prefab is open).
    pub world: &'a World,
    /// The selected entity ids, the active (last clicked) one last.
    pub selection: &'a [u64],
    /// World position -> screen position in the viewport (`None` behind the camera).
    /// Only set for [`EditorPlugin::viewport_ui`]; `None` in panels and menus.
    pub project: Option<&'a dyn Fn(Vec3) -> Option<Pos2>>,
    /// Where the camera looks (a point a few meters in front of it): a good spot for
    /// "add something here" actions.
    pub view_target: Vec3,
    pub(crate) commands: Vec<Command>,
    pub(crate) select: Option<Vec<u64>>,
    pub(crate) focus: Option<u64>,
    pub(crate) messages: Vec<(String, bool)>,
}

impl<'a> PluginCx<'a> {
    #[must_use]
    pub fn new(world: &'a World, selection: &'a [u64], view_target: Vec3) -> Self {
        Self {
            world,
            selection,
            project: None,
            view_target,
            commands: Vec::new(),
            select: None,
            focus: None,
            messages: Vec::new(),
        }
    }

    /// Run `command` after this call, through the undo history (one undo step each; use
    /// `Command::Batch` for several changes that should undo together).
    pub fn run(&mut self, command: Command) {
        self.commands.push(command);
    }

    /// Select these entities (the last one active).
    pub fn select(&mut self, ids: impl IntoIterator<Item = u64>) {
        self.select = Some(ids.into_iter().collect());
    }

    /// Point the camera at this entity (like double-clicking it in the hierarchy).
    pub fn focus(&mut self, id: u64) {
        self.focus = Some(id);
    }

    /// A status bar message (`error` shows it in red).
    pub fn message(&mut self, text: impl Into<String>, error: bool) {
        self.messages.push((text.into(), error));
    }

    /// The queued commands (for tests of a plugin).
    #[must_use]
    pub fn queued_commands(&self) -> &[Command] {
        &self.commands
    }
}

/// An editor extension. See the module docs. Every method has a do-nothing default.
pub trait EditorPlugin: Send + 'static {
    /// Shown as the panel's tab title and the "Plugins" submenu name.
    fn name(&self) -> &str;

    /// Whether the plugin has a panel (a bottom tab named after it).
    fn has_panel(&self) -> bool {
        false
    }

    /// Draw the plugin's panel (only called if [`EditorPlugin::has_panel`]).
    fn panel_ui(&mut self, _ui: &mut egui::Ui, _cx: &mut PluginCx<'_>) {}

    /// Whether the plugin has menu items ("Plugins > `name`").
    fn has_menu(&self) -> bool {
        false
    }

    /// Draw the menu items (only called if [`EditorPlugin::has_menu`]).
    fn menu_ui(&mut self, _ui: &mut egui::Ui, _cx: &mut PluginCx<'_>) {}

    /// The component types this plugin adds an inspector widget for.
    fn inspector_components(&self) -> &[&str] {
        &[]
    }

    /// Extra inspector UI for `component` of entity `entity` (one of
    /// [`EditorPlugin::inspector_components`]), drawn under its fields.
    fn inspector_ui(
        &mut self,
        _ui: &mut egui::Ui,
        _cx: &mut PluginCx<'_>,
        _entity: u64,
        _component: &str,
    ) {
    }

    /// Draw over the 3D viewport (edit mode). `cx.project` maps world -> screen.
    fn viewport_ui(&mut self, _painter: &egui::Painter, _cx: &mut PluginCx<'_>) {}
}

/// A registered plugin: shareable, lockable (see the module docs: "`&mut self` + a
/// `Mutex`").
pub struct PluginSlot(pub Mutex<Box<dyn EditorPlugin>>);

impl PluginSlot {
    /// Lock the plugin (never contended: only the UI thread calls plugins). A plugin
    /// that panicked earlier poisons the lock; we keep using it anyway (its state is
    /// whatever it was), the panic itself already took the editor down.
    pub fn lock(&self) -> std::sync::MutexGuard<'_, Box<dyn EditorPlugin>> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The plugin's name.
    #[must_use]
    pub fn name(&self) -> String {
        self.lock().name().to_owned()
    }
}

/// `game.with_editor_plugin(p)`: the editor-side builder method on `lg_game::Game`.
pub trait GameEditorExt {
    /// Add an editor plugin (shown in the order added). The server and the client ignore
    /// it.
    #[must_use]
    fn with_editor_plugin(self, plugin: impl EditorPlugin) -> Self;
}

impl GameEditorExt for lg_game::Game {
    fn with_editor_plugin(mut self, plugin: impl EditorPlugin) -> Self {
        let slot: Arc<PluginSlot> = Arc::new(PluginSlot(Mutex::new(Box::new(plugin))));
        self.editor_extensions.push(slot);
        self
    }
}

/// The editor plugins registered on `game` (other kinds of extensions are skipped).
#[must_use]
pub fn plugins_of(game: &lg_game::Game) -> Vec<Arc<PluginSlot>> {
    game.editor_extensions
        .iter()
        .filter_map(|ext| Arc::clone(ext).downcast::<PluginSlot>().ok())
        .collect()
}

/// The installed game's editor plugins (none if no game is installed).
#[must_use]
pub fn installed_plugins() -> Vec<Arc<PluginSlot>> {
    lg_game::project::installed().map_or_else(Vec::new, plugins_of)
}

/// What one round of plugin calls asked for, applied by the UI (`ui.rs`).
#[derive(Default)]
pub struct PluginRequests {
    pub commands: Vec<Command>,
    pub select: Option<Vec<u64>>,
    pub focus: Option<u64>,
    pub messages: Vec<(String, bool)>,
}

impl PluginRequests {
    /// Move `cx`'s queued requests here.
    pub fn take_from(&mut self, cx: &mut PluginCx<'_>) {
        self.commands.append(&mut cx.commands);
        if let Some(s) = cx.select.take() {
            self.select = Some(s);
        }
        if let Some(f) = cx.focus.take() {
            self.focus = Some(f);
        }
        self.messages.append(&mut cx.messages);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Counter {
        calls: u32,
    }

    impl EditorPlugin for Counter {
        fn name(&self) -> &str {
            "Counter"
        }

        fn has_panel(&self) -> bool {
            true
        }

        fn panel_ui(&mut self, _ui: &mut egui::Ui, cx: &mut PluginCx<'_>) {
            self.calls += 1;
            cx.run(Command::Spawn {
                name: Some(format!("made_{}", self.calls)),
                id: None,
                components: lg_reflect::Map::new(),
            });
            cx.select([7]);
        }
    }

    /// Registration goes through the type-erased `Game` list and comes back out as the
    /// same plugin; requests queued by a call are collected for the editor.
    #[test]
    fn plugins_registered_on_a_game_come_back_and_queue_requests() {
        let game = lg_game::Game::new("t", ".").with_editor_plugin(Counter { calls: 0 });
        // Something that is not an editor plugin is skipped.
        let mut game = game;
        game.editor_extensions.push(Arc::new(42_u32));
        let plugins = plugins_of(&game);
        assert_eq!(plugins.len(), 1);
        assert_eq!(plugins[0].name(), "Counter");
        assert!(plugins[0].lock().has_panel());

        let world = World::new();
        let ctx = egui::Context::default();
        let mut requests = PluginRequests::default();
        let _ = ctx.run_ui(egui::RawInput::default(), |ui| {
            let mut cx = PluginCx::new(&world, &[], Vec3::ZERO);
            plugins[0].lock().panel_ui(ui, &mut cx);
            assert_eq!(cx.queued_commands().len(), 1);
            requests.take_from(&mut cx);
        });
        assert_eq!(requests.commands.len(), 1);
        assert_eq!(requests.select, Some(vec![7]));
    }
}
