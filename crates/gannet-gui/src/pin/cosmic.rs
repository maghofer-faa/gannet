//! The pin on the COSMIC desktop: a "sticky window" stays above all others
//! and on every workspace.
//!
//! Wayland has no way for a window to ask for this itself. COSMIC lets
//! programs outside a sandbox do it for any open window, as its panel does,
//! so gannet looks for its own among them, over a connection of its own.

use std::sync::OnceLock;
use std::time::Duration;

use cosmic_protocols::toplevel_info::v1::client::{
    zcosmic_toplevel_handle_v1::{self as cosmic_window, State, ZcosmicToplevelHandleV1},
    zcosmic_toplevel_info_v1::{self as cosmic_info, ZcosmicToplevelInfoV1},
};
use cosmic_protocols::toplevel_management::v1::client::zcosmic_toplevel_manager_v1::{
    self as cosmic_manager, ZcosmicToplevelManagerV1,
};
use wayland_client::globals::{GlobalList, GlobalListContents, registry_queue_init};
use wayland_client::protocol::wl_registry::{self, WlRegistry};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, event_created_child};
use wayland_protocols::ext::foreign_toplevel_list::v1::client::{
    ext_foreign_toplevel_handle_v1::{self as window, ExtForeignToplevelHandleV1},
    ext_foreign_toplevel_list_v1::{self as list, ExtForeignToplevelListV1},
};

/// The first versions that know sticky windows.
const MANAGER: u32 = 3;
const INFO: u32 = 2;

/// How long COSMIC gets to change the window: this many looks, this far
/// apart.
const LOOKS: u32 = 20;
const BETWEEN_LOOKS: Duration = Duration::from_millis(10);

type Error = Box<dyn std::error::Error>;

/// Whether this desktop is a COSMIC with sticky windows. Asked once.
pub fn supported() -> bool {
    static SUPPORTED: OnceLock<bool> = OnceLock::new();
    *SUPPORTED.get_or_init(|| {
        connect().is_ok_and(|(globals, _)| {
            globals.contents().with_list(|all| {
                let has = |name: &str, version: u32| {
                    all.iter()
                        .any(|g| g.interface == name && g.version >= version)
                };
                has(ZcosmicToplevelManagerV1::interface().name, MANAGER)
                    && has(ZcosmicToplevelInfoV1::interface().name, INFO)
                    && has(ExtForeignToplevelListV1::interface().name, 1)
            })
        })
    })
}

/// Make the window called `title` sticky, or no longer. With several of that
/// name it is the active one: the pin was just pressed in it.
pub fn set_sticky(title: &str, on: bool) -> Result<(), Error> {
    let (globals, mut queue) = connect()?;
    let qh = queue.handle();
    let manager: ZcosmicToplevelManagerV1 = globals.bind(&qh, MANAGER..=MANAGER, ())?;
    let info: ZcosmicToplevelInfoV1 = globals.bind(&qh, INFO..=INFO, ())?;
    let _list: ExtForeignToplevelListV1 = globals.bind(&qh, 1..=1, ())?;

    let mut windows = Windows::default();
    // The open windows, then what COSMIC knows about those that may be ours.
    queue.roundtrip(&mut windows)?;
    windows.0.retain(|w| w.title == title);
    for w in &mut windows.0 {
        w.cosmic = Some(info.get_cosmic_toplevel(&w.handle, &qh, ()));
    }
    queue.roundtrip(&mut windows)?;

    let ours = match &windows.0[..] {
        [only] => only,
        all => all
            .iter()
            .find(|w| w.states.contains(&(State::Activated as u32)))
            .ok_or("the window was not found")?,
    };
    let ours = ours.cosmic.clone().ok_or("the window was not found")?;
    if on {
        manager.set_sticky(&ours);
    } else {
        manager.unset_sticky(&ours);
    }
    for _ in 0..LOOKS {
        queue.roundtrip(&mut windows)?;
        if windows.is_sticky(&ours) == on {
            return Ok(());
        }
        std::thread::sleep(BETWEEN_LOOKS);
    }
    Err("COSMIC left the window as it was".into())
}

fn connect() -> Result<(GlobalList, EventQueue<Windows>), Error> {
    Ok(registry_queue_init(&Connection::connect_to_env()?)?)
}

/// The open windows.
#[derive(Default)]
struct Windows(Vec<OpenWindow>);

struct OpenWindow {
    handle: ExtForeignToplevelHandleV1,
    title: String,
    cosmic: Option<ZcosmicToplevelHandleV1>,
    states: Vec<u32>,
}

impl Windows {
    fn is_sticky(&self, window: &ZcosmicToplevelHandleV1) -> bool {
        self.0.iter().any(|w| {
            w.cosmic.as_ref() == Some(window) && w.states.contains(&(State::Sticky as u32))
        })
    }
}

impl Dispatch<ExtForeignToplevelListV1, ()> for Windows {
    fn event(
        this: &mut Self,
        _: &ExtForeignToplevelListV1,
        event: list::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let list::Event::Toplevel { toplevel } = event {
            this.0.push(OpenWindow {
                handle: toplevel,
                title: String::new(),
                cosmic: None,
                states: Vec::new(),
            });
        }
    }

    event_created_child!(Self, ExtForeignToplevelListV1, [
        list::EVT_TOPLEVEL_OPCODE => (ExtForeignToplevelHandleV1, ()),
    ]);
}

impl Dispatch<ExtForeignToplevelHandleV1, ()> for Windows {
    fn event(
        this: &mut Self,
        handle: &ExtForeignToplevelHandleV1,
        event: window::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let window::Event::Title { title } = event
            && let Some(w) = this.0.iter_mut().find(|w| w.handle == *handle)
        {
            w.title = title;
        }
    }
}

impl Dispatch<ZcosmicToplevelHandleV1, ()> for Windows {
    fn event(
        this: &mut Self,
        handle: &ZcosmicToplevelHandleV1,
        event: cosmic_window::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        // The states are 32-bit numbers in this computer's byte order.
        if let cosmic_window::Event::State { state } = event
            && let Some(w) = this
                .0
                .iter_mut()
                .find(|w| w.cosmic.as_ref() == Some(handle))
        {
            w.states = state
                .as_chunks::<4>()
                .0
                .iter()
                .map(|b| u32::from_ne_bytes(*b))
                .collect();
        }
    }
}

// These tell nothing that is needed here.
impl Dispatch<ZcosmicToplevelInfoV1, ()> for Windows {
    fn event(
        _: &mut Self,
        _: &ZcosmicToplevelInfoV1,
        _: cosmic_info::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }

    // Only the first version sends these; the protocol still has them.
    event_created_child!(Self, ZcosmicToplevelInfoV1, [
        cosmic_info::EVT_TOPLEVEL_OPCODE => (ZcosmicToplevelHandleV1, ()),
    ]);
}

impl Dispatch<ZcosmicToplevelManagerV1, ()> for Windows {
    fn event(
        _: &mut Self,
        _: &ZcosmicToplevelManagerV1,
        _: cosmic_manager::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WlRegistry, GlobalListContents> for Windows {
    fn event(
        _: &mut Self,
        _: &WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}
