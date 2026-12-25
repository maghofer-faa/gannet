//! The Remote tab: this PC as others see it, whether it is visible on the
//! network, the PCs nearby (found on this subnet or added by address),
//! sending files to them, and what they send here.
//!
//! Primary task: send a file or folder to a PC nearby, and answer what
//! other PCs send. Offers waiting for an answer come first; then the PCs,
//! each with Send… (files can also be dropped onto a PC); then what this PC
//! sent and how it went. The switch makes this PC visible or not at once
//! (it starts or stops listening and announcing); copies already running
//! carry on.

use std::collections::BTreeSet;
use std::net::SocketAddr;
use std::path::PathBuf;

use gannet_api::v1::{
    AgentInfo, Device, DeviceList, DropList, DropState, IncomingOffer, OfferState, PairingList,
    PairingState, SendDropRequest, SentDrop, TrustedList,
};
use gannet_sys::firewall::{Closed, OpenError};
use gpui_kit::assets::IconName as Asset;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _, StyledExt as _,
    button::{Button, ButtonVariants as _},
    checkbox::Checkbox,
    h_flex,
    input::{Input, InputEvent, InputState},
    menu::{DropdownMenu as _, PopupMenuItem},
    tooltip::Tooltip,
    v_flex,
};
use gpui_kit::{
    AnyElement, AppContext as _, ClipboardItem, Context, Entity, ExternalPaths,
    InteractiveElement as _, IntoElement, ParentElement as _, Render, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, TestSupportExt as _, WeakEntity,
    Window, div, prelude::FluentBuilder as _, px,
};

use crate::agent_link::{AgentLink, DropCommand, TrustCommand};
use crate::firewall::Firewall;
use crate::model::human_bytes;
use crate::picker::{self, Ask, Remember};
use crate::ui::field_error;

/// First peer protocol that takes drops.
const DROP_VERSION: u32 = 8;
/// First peer protocol that pairs.
const PAIR_VERSION: u32 = 7;

/// What the Remote tab asks of the window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteEvent {
    /// Open New copy on this sender (`host:port`), browsing its exports.
    CopyFrom(String),
    /// A new transfer to this device.
    SendTo(crate::copy_form::SendTarget),
    /// Open Settings at Network.
    OpenSettings,
}

impl gpui_kit::EventEmitter<RemoteEvent> for RemoteView {}

/// A pairing to show: a request to answer, one this PC is making, or one
/// that did not work out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairingCard {
    /// Its id at the agent.
    pub id: String,
    /// The other PC asked this one.
    pub incoming: bool,
    /// The other PC, by name (or address while unknown).
    pub who: String,
    /// The other PC's fingerprint (empty until known).
    pub fingerprint: String,
    /// The six digits, spaced ("123 456"); empty until known.
    pub code: String,
    /// Still waiting for an answer.
    pub waiting: bool,
    /// Why it did not work, once it did not.
    pub failed: Option<String>,
}

/// Picks a folder to export, starting in `now`.
fn export_folder(now: &str) -> Ask {
    Ask::folder("Export a folder", "Export", "Export").starting(now)
}

/// `why` as a sentence: a capital first letter and a full stop.
fn sentence_case(why: &str) -> String {
    let mut s = why.trim().to_owned();
    if let Some(first) = s.get(..1) {
        s = first.to_uppercase() + &s[1..];
    }
    if !s.ends_with('.') {
        s.push('.');
    }
    s
}

/// "123456" as people read it: "123 456".
pub fn spaced_code(code: &str) -> String {
    if code.len() == 6 {
        format!("{} {}", &code[..3], &code[3..])
    } else {
        code.to_owned()
    }
}

/// The pairings worth showing: those waiting, and outgoing ones that were
/// declined or failed (until dismissed).
pub fn pairing_cards(list: &PairingList, dismissed: &BTreeSet<String>) -> Vec<PairingCard> {
    list.pairings
        .iter()
        .filter_map(|p| {
            let state = PairingState::try_from(p.state).unwrap_or(PairingState::Unspecified);
            let failed = match state {
                PairingState::PairingWaiting => None,
                PairingState::PairingDeclined | PairingState::PairingFailed
                    if !p.incoming && !dismissed.contains(&p.id) =>
                {
                    Some(if p.detail.is_empty() {
                        "declined".to_owned()
                    } else {
                        p.detail.clone()
                    })
                }
                _ => return None,
            };
            Some(PairingCard {
                id: p.id.clone(),
                incoming: p.incoming,
                who: if !p.name.is_empty() {
                    p.name.clone()
                } else if !p.words.is_empty() {
                    p.words.clone()
                } else {
                    p.address.clone()
                },
                fingerprint: p.fingerprint.clone(),
                code: spaced_code(&p.code),
                waiting: failed.is_none(),
                failed,
            })
        })
        .collect()
}

/// One nearby device, ready to show.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceRow {
    /// Stable identity: its fingerprint, or its address when not seen yet.
    pub key: String,
    /// The name it shows.
    pub name: String,
    /// Its two words and short code: "Wise Cherry · 7f3a".
    pub detail: String,
    /// Its system, as people write it (empty when not known).
    pub system: &'static str,
    /// Since when it is away, if it is.
    pub away: Option<String>,
    /// Where it is reached.
    pub addresses: String,
    /// Seen on the network now.
    pub found: bool,
    /// Added by address (can be removed).
    pub added: bool,
    /// This PC trusts it.
    pub trusted: bool,
    /// The address it was added by, to remove it.
    pub added_address: Option<String>,
    /// Its fingerprint (empty until seen).
    pub fingerprint: String,
    /// The address files are sent to.
    pub send_to: Option<String>,
    /// Why nothing can be sent to it, if nothing can.
    pub cannot_send: Option<&'static str>,
    /// It can be asked to pair (seen, new enough, not trusted yet).
    pub can_pair: bool,
    /// Trusted, and this PC asks before taking what it sends.
    pub asks: bool,
    /// What it exports to this PC, as the agent last asked; whether that is
    /// known yet (0 not yet, 1 known, 2 unreachable) and why not.
    pub exports: Vec<String>,
    pub exports_state: u32,
    pub exports_error: String,
}

/// The rows for the agent's device list, in its order (by name).
pub fn device_rows(list: &DeviceList) -> Vec<DeviceRow> {
    list.devices.iter().map(row).collect()
}

fn row(d: &Device) -> DeviceRow {
    let code = gannet_api::identity::parse_fingerprint(&d.fingerprint)
        .map(|fp| gannet_api::identity::short_code(&fp));
    let mut detail = Vec::new();
    if !d.words.is_empty() && d.words != d.name {
        detail.push(d.words.clone());
    }
    if let Some(code) = &code {
        detail.push(code.clone());
    }
    let system = match d.os.as_str() {
        "windows" => "Windows",
        "linux" => "Linux",
        "macos" => "macOS",
        _ => "",
    };
    DeviceRow {
        key: if d.fingerprint.is_empty() {
            format!("addr-{}", d.addresses.first().cloned().unwrap_or_default())
        } else {
            d.fingerprint.clone()
        },
        name: d.name.clone(),
        detail: detail.join(" \u{b7} "),
        system,
        away: (!d.discovered && !d.answers).then(|| "Not seen on the network".to_owned()),
        addresses: shown_address(&d.addresses),
        found: d.discovered || d.answers,
        added: d.added,
        trusted: d.trusted,
        added_address: d.added.then(|| {
            // An older agent does not say which it was.
            let first = || d.addresses.first().cloned().unwrap_or_default();
            Some(d.added_address.clone())
                .filter(|a| !a.is_empty())
                .unwrap_or_else(first)
        }),
        fingerprint: d.fingerprint.clone(),
        send_to: best_address(&d.addresses),
        can_pair: !d.trusted && !d.fingerprint.is_empty() && d.protocol_version >= PAIR_VERSION,
        asks: false,
        exports: d.exports.clone(),
        exports_state: d.exports_state,
        exports_error: d.exports_error.clone(),
        cannot_send: if d.fingerprint.is_empty() {
            Some("Not seen on the network yet")
        } else if d.protocol_version < DROP_VERSION {
            Some("That PC's gannet is too old to receive files; update it")
        } else {
            None
        },
    }
}

/// A trusted PC that is not on the network now.
pub fn offline_trusted_row(d: &gannet_api::v1::TrustedDevice) -> DeviceRow {
    let code = gannet_api::identity::parse_fingerprint(&d.fingerprint)
        .map(|fp| gannet_api::identity::short_code(&fp))
        .unwrap_or_default();
    let mut detail = vec![];
    if !d.words.is_empty() && d.words != d.name {
        detail.push(d.words.clone());
    }
    if !code.is_empty() {
        detail.push(code);
    }
    let away = if d.last_seen_unix > 0 {
        format!(
            "Away, last seen {}",
            crate::model::local_time(
                i64::try_from(d.last_seen_unix)
                    .unwrap_or(0)
                    .saturating_mul(1_000_000_000)
            )
        )
    } else {
        "Not on the network now".to_owned()
    };
    DeviceRow {
        key: d.fingerprint.clone(),
        name: if d.name.is_empty() {
            d.words.clone()
        } else {
            d.name.clone()
        },
        detail: detail.join(" \u{b7} "),
        system: "",
        away: Some(away),
        addresses: String::new(),
        found: false,
        added: false,
        trusted: true,
        added_address: None,
        fingerprint: d.fingerprint.clone(),
        send_to: None,
        cannot_send: Some("Not on the network now"),
        can_pair: false,
        asks: d.ask_before_receiving,
        exports: Vec::new(),
        exports_state: 2,
        exports_error: "not on the network now".into(),
    }
}

/// What a drop holds, for people: "reel1 · folder · 2 files · 3.0 MB".
pub fn what_it_is(item: &str, dir: bool, files: u64, bytes: u64) -> String {
    let mut parts = vec![item.to_owned()];
    if dir {
        parts.push("folder".to_owned());
    }
    if files > 0 {
        parts.push(format!("{files} file{}", if files == 1 { "" } else { "s" }));
        parts.push(human_bytes(bytes));
    }
    parts.join(" \u{b7} ")
}

/// An offer waiting for an answer, ready to show.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OfferCard {
    /// Its number at the agent.
    pub id: u64,
    /// Who sends it.
    pub from: String,
    /// The sending PC is trusted.
    pub trusted: bool,
    /// What it holds.
    pub what: String,
    /// Where Accept puts it; empty when the settings say to ask.
    pub dest: String,
    /// Why the last copy failed, if one did.
    pub error: String,
    /// The sending PC's fingerprint.
    pub fingerprint: String,
    /// The file or folder's name.
    pub item: String,
}

/// The offers still waiting, newest first.
pub fn offer_cards(list: &DropList) -> Vec<OfferCard> {
    list.offers
        .iter()
        .filter(|o| o.state == OfferState::OfferWaiting as i32)
        .map(|o: &IncomingOffer| OfferCard {
            id: o.id,
            from: o.name.clone(),
            trusted: o.trusted,
            what: what_it_is(&o.item, o.dir, o.files, o.bytes),
            dest: o.dest.clone(),
            error: o.error.clone(),
            fingerprint: o.fingerprint.clone(),
            item: o.item.clone(),
        })
        .collect()
}

/// Something this PC sent, ready to show.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SentRow {
    /// Its token.
    pub token: String,
    /// Who it went to.
    pub to: String,
    /// What it holds.
    pub what: String,
    /// Where it stands, in words.
    pub state: String,
    /// It can still be taken back.
    pub live: bool,
    /// It failed or was refused.
    pub bad: bool,
}

/// What this PC sent, newest first.
pub fn sent_rows(list: &DropList) -> Vec<SentRow> {
    list.sent
        .iter()
        .map(|d: &SentDrop| {
            let state = DropState::try_from(d.state).unwrap_or(DropState::Unspecified);
            let (text, live, bad) = match state {
                DropState::DropPreparing => ("Counting files…".to_owned(), true, false),
                DropState::DropOffered => ("Waiting for them to accept".to_owned(), true, false),
                DropState::DropCopying => ("Being copied".to_owned(), true, false),
                DropState::DropDone => ("Copied".to_owned(), false, false),
                DropState::DropDeclined => ("Declined".to_owned(), false, true),
                DropState::DropFailed => (format!("Not sent: {}", d.detail), false, true),
                DropState::DropCancelled => ("Taken back".to_owned(), false, false),
                DropState::DropExpired => ("Not copied within a day".to_owned(), false, true),
                DropState::Unspecified => (String::new(), false, false),
            };
            SentRow {
                token: d.token.clone(),
                to: d.device_name.clone(),
                what: what_it_is(&d.item, d.dir, d.files, d.bytes),
                state: text,
                live,
                bad,
            }
        })
        .collect()
}

/// The address to reach a PC by: a LAN IPv4 one, then any other that is
/// not loopback (loopback only if there is nothing else).
pub fn best_address(addresses: &[String]) -> Option<String> {
    use std::net::SocketAddr;
    let rank = |a: &String| match a.parse::<SocketAddr>() {
        Ok(s) if s.ip().is_loopback() => 3,
        Ok(SocketAddr::V4(_)) => 0,
        Ok(SocketAddr::V6(v6)) if (v6.ip().segments()[0] & 0xffc0) == 0xfe80 => 2,
        Ok(SocketAddr::V6(_)) => 1,
        // A host name as added: what the user typed.
        Err(_) => 0,
    };
    addresses.iter().min_by_key(|a| rank(a)).cloned()
}

/// The address worth showing first ([`best_address`]), and how many more
/// there are: "192.168.1.5:7700 (+3)".
pub fn shown_address(addresses: &[String]) -> String {
    let Some(best) = best_address(addresses) else {
        return String::new();
    };
    match addresses.len() {
        1 => best,
        n => format!("{best} (+{})", n - 1),
    }
}

/// This PC for the card: its name, and its two words with the short code.
pub fn this_pc_card(info: &AgentInfo) -> Option<(String, String)> {
    let fp = gannet_api::identity::parse_fingerprint(&info.fingerprint)?;
    let code = gannet_api::identity::short_code(&fp);
    let name = if info.device_name.is_empty() {
        info.device_words.clone()
    } else {
        info.device_name.clone()
    };
    let under = if name == info.device_words {
        format!("{} \u{b7} {code}", info.hostname)
    } else {
        format!(
            "{} \u{b7} {code} \u{b7} {}",
            info.device_words, info.hostname
        )
    };
    Some((name, under))
}

/// The Remote tab's state; lives as long as the window.
pub struct RemoteView {
    link: AgentLink,
    info: Option<AgentInfo>,
    devices: Option<DeviceList>,
    drops: Option<DropList>,
    pairings: Option<PairingList>,
    trusted: Option<TrustedList>,
    /// Failed pairings the user has seen.
    dismissed: BTreeSet<String>,
    /// Offers being answered and drops being taken back.
    busy: BTreeSet<String>,
    /// Why the last send, accept or take-back did not work.
    notice: Option<String>,
    switching: bool,
    switch_error: Option<String>,
    address: Entity<InputState>,
    /// The field to add a device by address shows.
    adding_open: bool,
    adding: bool,
    add_error: Option<String>,
    /// The agent's settings, for where received transfers go (loaded when
    /// the tab shows), and a change to them being saved.
    settings: Option<gannet_api::v1::AgentSettings>,
    saving_receive: bool,
    receive_error: Option<String>,
    encrypt_error: Option<String>,
    /// This PC's name or an export's name being typed, in `edit_input`.
    editing: Option<Editing>,
    edit_input: Entity<InputState>,
    name_error: Option<String>,
    /// Why the last change to the exports did not take, or what it needs.
    exports_note: Option<String>,
    firewall: FirewallState,
    _address: Subscription,
    _edit: Subscription,
    _activation: Subscription,
}

/// What is known about this PC's firewall, where it listens now.
#[derive(Default)]
struct FirewallState {
    /// The address last looked for (`None`: this PC is not visible).
    listen: Option<SocketAddr>,
    /// It keeps other PCs out, or may.
    closed: Option<Closed>,
    /// The password is being asked for.
    opening: bool,
    /// The commands are on the clipboard.
    copied: bool,
    /// Why the ports were not opened.
    error: Option<String>,
    /// What was opened just now.
    opened: Option<String>,
}

/// A change to one export.
pub type ExportChange = Box<dyn FnOnce(&mut gannet_api::v1::Export)>;

/// What `edit_input` renames.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Editing {
    Name,
    Export(usize),
}

/// Where a settings change's answer is shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SaveSlot {
    Receive,
    Encrypt,
    Name,
    Exports,
}

impl std::fmt::Debug for RemoteView {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteView")
            .field("switching", &self.switching)
            .finish_non_exhaustive()
    }
}

impl RemoteView {
    /// A Remote tab for the agent behind `link`.
    pub fn new(link: AgentLink, window: &mut Window, cx: &mut Context<'_, Self>) -> Self {
        let address =
            cx.new(|cx| InputState::new(window, cx).placeholder("host:port, e.g. scanner1:7700"));
        let sub = cx.subscribe_in(
            &address,
            window,
            |this: &mut Self, _, event: &InputEvent, window, cx| match event {
                InputEvent::Change => {
                    this.add_error = None;
                    cx.notify();
                }
                InputEvent::PressEnter { .. } => this.add_device(window, cx),
                _ => {}
            },
        );
        let edit_input = cx.new(|cx| InputState::new(window, cx));
        let edit_sub = cx.subscribe_in(
            &edit_input,
            window,
            |this: &mut Self, _, event: &InputEvent, window, cx| match event {
                InputEvent::PressEnter { .. } => this.commit_edit(window, cx),
                InputEvent::Blur => {
                    this.editing = None;
                    cx.notify();
                }
                InputEvent::Change => {
                    this.name_error = None;
                    cx.notify();
                }
                _ => {}
            },
        );
        // Back from a terminal where the commands were run, say.
        let activation = cx.observe_window_activation(window, |this: &mut Self, window, cx| {
            let shown = this.firewall.closed.is_some();
            if window.is_window_active() && shown && !this.firewall.opening {
                this.look_at_firewall(cx);
            }
        });
        Self {
            link,
            firewall: FirewallState::default(),
            _activation: activation,
            editing: None,
            edit_input,
            name_error: None,
            exports_note: None,
            _edit: edit_sub,
            info: None,
            devices: None,
            drops: None,
            pairings: None,
            trusted: None,
            dismissed: BTreeSet::new(),
            busy: BTreeSet::new(),
            notice: None,
            switching: false,
            switch_error: None,
            address,
            adding_open: false,
            adding: false,
            add_error: None,
            settings: None,
            saving_receive: false,
            receive_error: None,
            encrypt_error: None,
            _address: sub,
        }
    }

    /// Read the agent's settings again (where received transfers go).
    pub fn load_settings(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        let answer = self.link.settings();
        cx.spawn_in(window, async move |this, cx| {
            if let Ok(Ok(settings)) = answer.await {
                let _ = this.update(cx, |this, cx| {
                    this.settings = Some(settings);
                    cx.notify();
                });
            }
        })
        .detach();
    }

    /// Where received transfers go, and whether this PC asks every time.
    pub fn receive(&self) -> Option<(String, bool)> {
        self.settings
            .as_ref()
            .map(|s| (s.receive_folder.clone(), s.ask_receive_folder))
    }

    /// Whether this PC only copies encrypted; `None` before the settings are
    /// read, and from an agent that can't encrypt.
    pub fn encrypts(&self) -> Option<bool> {
        self.settings.as_ref().and_then(|s| s.encrypt)
    }

    /// Save a change to where received transfers go.
    fn save_receive(
        &mut self,
        change: impl FnOnce(&mut gannet_api::v1::AgentSettings) + 'static,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.save_settings(SaveSlot::Receive, change, window, cx);
    }

    /// Change the agent's settings file: read it fresh (Settings may have
    /// saved since), apply `change`, save; the answer shows at `slot`.
    fn save_settings(
        &mut self,
        slot: SaveSlot,
        change: impl FnOnce(&mut gannet_api::v1::AgentSettings) + 'static,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.saving_receive = true;
        self.set_note(slot, None);
        cx.notify();
        let (fresh, link) = (self.link.settings(), self.link.clone());
        cx.spawn_in(window, async move |this, cx| {
            let result = async {
                let mut settings = fresh
                    .await
                    .map_err(|_| "the agent did not answer".to_owned())??;
                change(&mut settings);
                let saved = link
                    .update_settings(settings.clone())
                    .await
                    .map_err(|_| "the agent did not answer".to_owned())?
                    .map_err(|e| e.message)?;
                Ok::<_, String>((
                    saved.settings.unwrap_or(settings),
                    saved.restart_needed,
                    saved.message,
                ))
            }
            .await;
            let _ = this.update(cx, |this, cx| {
                this.saving_receive = false;
                match result {
                    Ok((settings, restart, message)) => {
                        this.settings = Some(settings);
                        this.editing = None;
                        if restart {
                            this.set_note(slot, Some(format!("Saved. {message}")));
                        }
                    }
                    Err(e) => this.set_note(slot, Some(format!("Couldn't change this: {e}."))),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn set_note(&mut self, slot: SaveSlot, note: Option<String>) {
        match slot {
            SaveSlot::Receive => self.receive_error = note,
            SaveSlot::Encrypt => self.encrypt_error = note,
            SaveSlot::Name => self.name_error = note,
            SaveSlot::Exports => self.exports_note = note,
        }
    }

    /// Start typing a new name for this PC or an export.
    pub fn start_edit(&mut self, what: Editing, window: &mut Window, cx: &mut Context<'_, Self>) {
        let current = match what {
            Editing::Name => self.settings.as_ref().map(|s| s.device_name.clone()),
            Editing::Export(ix) => self
                .settings
                .as_ref()
                .and_then(|s| s.exports.get(ix))
                .map(|e| e.name.clone()),
        };
        let Some(current) = current else {
            return;
        };
        let placeholder = match (what, self.info.as_ref()) {
            (Editing::Name, Some(i)) => i.device_words.clone(),
            _ => "Name".to_owned(),
        };
        self.edit_input.update(cx, |i, cx| {
            i.set_placeholder(placeholder, window, cx);
            i.set_value(current, window, cx);
            i.focus(window, cx);
        });
        self.name_error = None;
        self.editing = Some(what);
        cx.notify();
    }

    /// Save what was typed.
    fn commit_edit(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        let Some(what) = self.editing else {
            return;
        };
        let text = self.edit_input.read(cx).value().trim().to_owned();
        match what {
            Editing::Name => {
                self.save_settings(SaveSlot::Name, move |s| s.device_name = text, window, cx);
            }
            Editing::Export(ix) => self.save_settings(
                SaveSlot::Exports,
                move |s| {
                    if let Some(e) = s.exports.get_mut(ix) {
                        e.name = text;
                    }
                },
                window,
                cx,
            ),
        }
    }

    /// The exports in the settings file, once read.
    pub fn exports(&self) -> Option<&[gannet_api::v1::Export]> {
        self.settings.as_ref().map(|s| s.exports.as_slice())
    }

    /// Share another folder: ask for it; it is named after the folder and
    /// shown to trusted PCs only.
    fn add_export(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        self.pick_folder(export_folder(""), window, cx, |this, dir, window, cx| {
            this.add_export_at(dir, window, cx);
        });
    }

    /// Pick one folder of this PC, for `then`.
    fn pick_folder(
        &self,
        ask: Ask,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
        then: impl Fn(&mut Self, String, &mut Window, &mut Context<'_, Self>) + 'static,
    ) {
        let this = cx.weak_entity();
        picker::open(ask, window, cx, move |paths, window, cx| {
            if let Some(dir) = paths.into_iter().next() {
                let dir = dir.to_string_lossy().into_owned();
                let _ = this.update(cx, |this, cx| then(this, dir, window, cx));
            }
        });
    }

    /// Export the folder at `path`, named after it (made unique).
    pub fn add_export_at(&mut self, path: String, window: &mut Window, cx: &mut Context<'_, Self>) {
        self.save_settings(
            SaveSlot::Exports,
            move |s| {
                let base = crate::settings_model::folder_name(&path);
                let base = if base.is_empty() {
                    "export".to_owned()
                } else {
                    base
                };
                let mut name = base.clone();
                let mut n = 2;
                while s.exports.iter().any(|e| e.name.eq_ignore_ascii_case(&name)) {
                    name = format!("{base} {n}");
                    n += 1;
                }
                s.exports.push(gannet_api::v1::Export {
                    name,
                    path,
                    audience: gannet_api::v1::ExportAudience::ExportTrusted as i32,
                    devices: Vec::new(),
                });
            },
            window,
            cx,
        );
    }

    /// Change export `ix` with `change` (its folder, who sees it), or
    /// remove it (`None`).
    pub fn change_export(
        &mut self,
        ix: usize,
        change: Option<ExportChange>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.save_settings(
            SaveSlot::Exports,
            move |s| match change {
                Some(f) => {
                    if let Some(e) = s.exports.get_mut(ix) {
                        f(e);
                    }
                }
                None if ix < s.exports.len() => {
                    s.exports.remove(ix);
                }
                None => {}
            },
            window,
            cx,
        );
    }

    /// Point export `ix` at another folder.
    fn browse_export(&mut self, ix: usize, window: &mut Window, cx: &mut Context<'_, Self>) {
        let now = (self.exports())
            .and_then(|e| e.get(ix))
            .map_or(String::new(), |e| e.path.clone());
        self.pick_folder(
            export_folder(&now),
            window,
            cx,
            move |this, path, window, cx| {
                this.change_export(ix, Some(Box::new(move |e| e.path = path)), window, cx);
            },
        );
    }

    /// Ask for the folder received transfers go to.
    fn browse_receive(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        let now = (self.settings.as_ref()).map_or(String::new(), |s| s.receive_folder.clone());
        let ask = Ask::folder("Receive transfers in", "Receive here", "Receive in").starting(&now);
        self.pick_folder(ask, window, cx, |this, dir, window, cx| {
            this.save_receive(move |s| s.receive_folder = dir, window, cx);
        });
    }

    /// Take what the agent reported last.
    pub fn update(&mut self, s: &crate::model::Snapshot, cx: &mut Context<'_, Self>) {
        if self.info != s.info
            || self.devices != s.devices
            || self.drops != s.drops
            || self.pairings != s.pairings
            || self.trusted != s.trusted
        {
            self.info = s.info.clone();
            self.devices = s.devices.clone();
            self.drops = s.drops.clone();
            self.pairings = s.pairings.clone();
            self.trusted = s.trusted.clone();
            self.follow_listen(cx);
            cx.notify();
        }
    }

    /// Look at the firewall when this PC became visible, or listens
    /// somewhere else.
    fn follow_listen(&mut self, cx: &mut Context<'_, Self>) {
        let listen = (self.info.as_ref()).and_then(|i| i.listen.parse::<SocketAddr>().ok());
        if self.firewall.listen != listen {
            self.firewall = FirewallState {
                listen,
                ..FirewallState::default()
            };
            self.look_at_firewall(cx);
        }
    }

    fn look_at_firewall(&mut self, cx: &mut Context<'_, Self>) {
        let (Some(listen), Some(firewall)) = (self.firewall.listen, Firewall::current(cx)) else {
            return;
        };
        let look = (cx.background_executor()).spawn(async move { (firewall.check)(listen) });
        cx.spawn(async move |this, cx| {
            let found = look.await;
            let _ = this.update(cx, |this, cx| {
                // Not if things have moved on meanwhile.
                if this.firewall.listen == Some(listen) && !this.firewall.opening {
                    let done = crate::prefs::current(cx).firewall_done;
                    this.firewall.closed = found.filter(|c| !done.contains(&c.key()));
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// The firewall that keeps other PCs out, or may.
    pub fn firewall(&self) -> Option<&Closed> {
        self.firewall.closed.as_ref()
    }

    /// Open the ports; the system asks for a password.
    pub fn open_firewall(&mut self, cx: &mut Context<'_, Self>) {
        let (Some(listen), Some(closed), Some(firewall)) = (
            self.firewall.listen,
            self.firewall.closed.clone(),
            Firewall::current(cx),
        ) else {
            return;
        };
        if self.firewall.opening {
            return;
        }
        self.firewall.opening = true;
        self.firewall.error = None;
        cx.notify();
        let of = closed.clone();
        let run = cx.background_executor().spawn(async move {
            (firewall.open)(&of)?;
            // Where the rules can be read, see that it worked.
            Ok::<_, OpenError>((firewall.check)(listen))
        });
        cx.spawn(async move |this, cx| {
            let result = run.await;
            let _ = this.update(cx, |this, cx| {
                let result = match result {
                    Ok(Some(c)) if !c.sure => {
                        // Its rules can't be read, next time either.
                        this.forget_firewall(&c, cx);
                        Ok(None)
                    }
                    other => other,
                };
                if this.firewall.listen != Some(listen) {
                    return;
                }
                this.firewall.opening = false;
                match result {
                    Ok(None) => {
                        this.firewall.closed = None;
                        this.firewall.opened = Some(format!(
                            "Opened {} in the firewall ({}).",
                            closed.ports(),
                            closed.firewall
                        ));
                    }
                    Ok(Some(still)) => {
                        this.firewall.error = Some(format!("{} is still closed.", still.ports()));
                        this.firewall.closed = Some(still);
                    }
                    Err(e) => this.firewall.error = Some(crate::firewall::why_not(&e)),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Don't mention this firewall again.
    pub fn dismiss_firewall(&mut self, cx: &mut Context<'_, Self>) {
        if let Some(closed) = self.firewall.closed.take() {
            self.forget_firewall(&closed, cx);
            self.firewall.error = None;
            cx.notify();
        }
    }

    fn forget_firewall(&self, closed: &Closed, cx: &mut Context<'_, Self>) {
        let key = closed.key();
        crate::prefs::update(cx, |p| {
            if !p.firewall_done.contains(&key) {
                p.firewall_done.push(key);
            }
        });
    }

    /// What the firewall keeps out, with what to do about it. `id` starts the
    /// parts' names; `view` is this view.
    pub fn firewall_notice(
        &self,
        id: &str,
        view: &WeakEntity<Self>,
        cx: &gpui_kit::App,
    ) -> Option<AnyElement> {
        let state = &self.firewall;
        let closed = state.closed.as_ref()?;
        let attention = crate::palette::semantic(cx).attention;
        let part = |name: &str| SharedString::from(format!("{id}-{name}"));
        let (open, copy, dismiss) = (view.clone(), view.clone(), view.clone());
        let buttons = h_flex()
            .flex_none()
            .gap_1()
            .child(
                Button::new(part("open"))
                    .xsmall()
                    .outline()
                    .label("Open the ports…")
                    .tooltip(format!(
                        "Opens {} for good. Asks for an administrator's password.",
                        closed.ports()
                    ))
                    .loading(state.opening)
                    .disabled(state.opening)
                    .on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        let _ = open.update(cx, |v, cx| v.open_firewall(cx));
                    }),
            )
            .child(
                Button::new(part("copy"))
                    .xsmall()
                    .ghost()
                    .label(if state.copied {
                        "Copied"
                    } else {
                        "Copy the commands"
                    })
                    .tooltip("To run in a terminal yourself")
                    .on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        let _ = copy.update(cx, |v, cx| {
                            if let Some(closed) = &v.firewall.closed {
                                let commands = closed.for_terminal();
                                cx.write_to_clipboard(ClipboardItem::new_string(commands));
                                v.firewall.copied = true;
                                cx.notify();
                            }
                        });
                    }),
            )
            .child(
                Button::new(part("dismiss"))
                    .xsmall()
                    .ghost()
                    .icon(IconName::Close)
                    .tooltip("Don't show this again")
                    .disabled(state.opening)
                    .on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        let _ = dismiss.update(cx, |v, cx| v.dismiss_firewall(cx));
                    }),
            );
        Some(
            v_flex()
                .id(part("notice"))
                .test_support()
                .min_w_0()
                .gap_1()
                .child(
                    h_flex()
                        .flex_wrap()
                        .gap_2()
                        .child(
                            // Next to the buttons where both fit, above them
                            // where not.
                            div()
                                .min_w_0()
                                .text_xs()
                                .text_color(attention)
                                .child(crate::firewall::meaning(closed)),
                        )
                        .child(buttons),
                )
                .when_some(state.error.clone(), |this, e| {
                    this.child(field_error(part("error"), e, cx))
                })
                .into_any_element(),
        )
    }

    /// The pairings shown.
    /// How many things wait for an answer here: offers, and requests to
    /// pair from other PCs. The Remote tab shows the count.
    /// Requests to pair waiting for this PC's answer (offers wait in
    /// Transfers).
    pub fn waiting_count(&self) -> usize {
        self.pairings()
            .iter()
            .filter(|p| p.incoming && p.waiting)
            .count()
    }

    /// Decline offer `id` from `from`.
    pub fn decline(
        &mut self,
        id: u64,
        from: &str,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.drop_command(
            format!("offer-{id}"),
            DropCommand::Decline(id),
            format!("decline what {from} sends"),
            window,
            cx,
        );
    }

    /// Take what the trusted PC `fingerprint` sends without asking.
    pub fn always_accept(
        &mut self,
        fingerprint: String,
        name: &str,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.trust_command(
            format!("ask-{fingerprint}"),
            TrustCommand::Ask(fingerprint, false),
            format!("change how {name}'s transfers are taken"),
            window,
            cx,
        );
    }

    /// Whether offer `id` is being answered.
    pub fn is_busy(&self, key: &str) -> bool {
        self.busy.contains(key)
    }

    /// Why the last command on this tab did not work.
    pub fn take_notice(&mut self) -> Option<String> {
        self.notice.take()
    }

    pub fn pairings(&self) -> Vec<PairingCard> {
        self.pairings
            .as_ref()
            .map(|p| pairing_cards(p, &self.dismissed))
            .unwrap_or_default()
    }

    /// Run a trust command; `key` marks its buttons busy meanwhile.
    fn trust_command(
        &mut self,
        key: String,
        command: TrustCommand,
        what: String,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if !self.busy.insert(key.clone()) {
            return;
        }
        self.notice = None;
        cx.notify();
        let answer = self.link.trust_command(command);
        cx.spawn_in(window, async move |this, cx| {
            let result = answer
                .await
                .unwrap_or_else(|_| Err("the connection to the agent has ended".into()));
            let _ = this.update(cx, |this, cx| {
                this.busy.remove(&key);
                if let Err(e) = result {
                    this.notice = Some(format!("Couldn't {what}: {e}"));
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Ask the PC of `row` to pair.
    pub fn pair(&mut self, row: &DeviceRow, window: &mut Window, cx: &mut Context<'_, Self>) {
        let Some(address) = row.send_to.clone() else {
            return;
        };
        self.trust_command(
            format!("pair-{}", row.key),
            TrustCommand::Pair(address, row.fingerprint.clone()),
            format!("ask {} to trust this PC", row.name),
            window,
            cx,
        );
    }

    /// The offers waiting for an answer.
    pub fn offers(&self) -> Vec<OfferCard> {
        self.drops.as_ref().map(offer_cards).unwrap_or_default()
    }

    /// What this PC sent.
    pub fn sent(&self) -> Vec<SentRow> {
        self.drops.as_ref().map(sent_rows).unwrap_or_default()
    }

    /// Why the last send, accept or take-back did not work.
    pub fn notice(&self) -> Option<&str> {
        self.notice.as_deref()
    }

    /// Send each of `paths` to the PC of `row`.
    pub fn send_paths(
        &mut self,
        row: &DeviceRow,
        paths: Vec<PathBuf>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let Some(address) = row.send_to.clone() else {
            return;
        };
        self.notice = None;
        cx.notify();
        for path in paths {
            let shown = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.display().to_string());
            let answer = self
                .link
                .drop_command(DropCommand::Send(Box::new(SendDropRequest {
                    path: path.display().to_string(),
                    address: address.clone(),
                    fingerprint: row.fingerprint.clone(),
                    filter: None,
                })));
            let to = row.name.clone();
            cx.spawn_in(window, async move |this, cx| {
                let result = answer
                    .await
                    .unwrap_or_else(|_| Err("the connection to the agent has ended".into()));
                if let Err(e) = result {
                    let _ = this.update(cx, |this, cx| {
                        this.notice = Some(format!("Couldn't send {shown} to {to}: {e}"));
                        cx.notify();
                    });
                }
            })
            .detach();
        }
    }

    /// Run a drop command; `key` marks the button busy meanwhile.
    fn drop_command(
        &mut self,
        key: String,
        command: DropCommand,
        what: String,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if !self.busy.insert(key.clone()) {
            return;
        }
        self.notice = None;
        cx.notify();
        let answer = self.link.drop_command(command);
        cx.spawn_in(window, async move |this, cx| {
            let result = answer
                .await
                .unwrap_or_else(|_| Err("the connection to the agent has ended".into()));
            let _ = this.update(cx, |this, cx| {
                this.busy.remove(&key);
                if let Err(e) = result {
                    this.notice = Some(format!("Couldn't {what}: {e}"));
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Accept offer `id` into its default folder, or into one picked now
    /// (`pick`, or when the settings say to ask).
    pub fn accept(
        &mut self,
        card: &OfferCard,
        pick: bool,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let (id, from) = (card.id, card.from.clone());
        if !pick && !card.dest.is_empty() {
            self.drop_command(
                format!("offer-{id}"),
                DropCommand::Accept(id, String::new()),
                format!("accept what {from} sends"),
                window,
                cx,
            );
            return;
        }
        let ask = Ask::folder(
            format!("Put what {from} sends in"),
            "Put it here",
            "Put it in",
        )
        .starting(&card.dest)
        .remembering(Remember::To);
        self.pick_folder(ask, window, cx, move |this, dir, window, cx| {
            this.drop_command(
                format!("offer-{id}"),
                DropCommand::Accept(id, dir),
                format!("accept what {from} sends"),
                window,
                cx,
            );
        });
    }

    /// Visible, but only to programs on this PC (listening on loopback).
    pub fn is_loopback_only(&self) -> bool {
        self.info
            .as_ref()
            .is_some_and(|i| i.listen.starts_with("127.") || i.listen.starts_with("[::1]"))
    }

    /// Whether this PC listens (is visible) now.
    pub fn is_visible(&self) -> bool {
        self.info.as_ref().is_some_and(|i| !i.listen.is_empty())
    }

    /// The devices that export something to this PC.
    pub fn sources(&self) -> Vec<crate::picker::Device> {
        (self.rows().into_iter())
            .filter(|r| r.exports_state == 1 && !r.exports.is_empty())
            .filter_map(|r| {
                Some(crate::picker::Device {
                    address: r.send_to?,
                    fingerprint: r.fingerprint,
                    name: r.name,
                    exports: r.exports,
                })
            })
            .collect()
    }

    /// The device rows shown.
    pub fn rows(&self) -> Vec<DeviceRow> {
        let mut rows = self.devices.as_ref().map(device_rows).unwrap_or_default();
        if let Some(t) = &self.trusted {
            for r in &mut rows {
                r.asks = t
                    .devices
                    .iter()
                    .any(|d| d.fingerprint == r.fingerprint && d.ask_before_receiving);
            }
            // Trusted PCs not on the network now are listed too, so they
            // can be seen and stopped trusting.
            for d in &t.devices {
                if !rows.iter().any(|r| r.fingerprint == d.fingerprint) {
                    rows.push(offline_trusted_row(d));
                }
            }
        }
        rows
    }

    /// Why the last switch did not work, if it did not.
    pub fn switch_error(&self) -> Option<&str> {
        self.switch_error.as_deref()
    }

    /// Make this PC visible or not; the card follows the agent's answer.
    pub fn set_visible(&mut self, visible: bool, window: &mut Window, cx: &mut Context<'_, Self>) {
        if self.switching {
            return;
        }
        self.switching = true;
        self.switch_error = None;
        cx.notify();
        let answer = self.link.set_visible(visible);
        cx.spawn_in(window, async move |this, cx| {
            let result = answer
                .await
                .unwrap_or_else(|_| Err("the connection to the agent has ended".into()));
            let _ = this.update(cx, |this, cx| {
                this.switching = false;
                match result {
                    Ok(listen) => {
                        if let Some(info) = &mut this.info {
                            info.listen = listen;
                        }
                        this.follow_listen(cx);
                    }
                    Err(e) => this.switch_error = Some(e),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn add_device(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        let address = self.address.read(cx).value().trim().to_owned();
        if address.is_empty() || self.adding {
            return;
        }
        self.adding = true;
        self.add_error = None;
        cx.notify();
        let answer = self.link.change_device(true, address);
        cx.spawn_in(window, async move |this, cx| {
            let result = answer
                .await
                .unwrap_or_else(|_| Err("the connection to the agent has ended".into()));
            let _ = this.update_in(cx, |this, window, cx| {
                this.adding = false;
                match result {
                    Ok(list) => {
                        this.devices = Some(list);
                        this.adding_open = false;
                        this.address
                            .update(cx, |i, cx| i.set_value(String::new(), window, cx));
                    }
                    Err(e) => this.add_error = Some(e),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn remove_device(&mut self, address: String, window: &mut Window, cx: &mut Context<'_, Self>) {
        let answer = self.link.change_device(false, address);
        cx.spawn_in(window, async move |this, cx| {
            if let Ok(Ok(list)) = answer.await {
                let _ = this.update(cx, |this, cx| {
                    this.devices = Some(list);
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn render_this_pc(&self, cx: &Context<'_, Self>) -> AnyElement {
        let theme = cx.theme();
        let visible = self.is_visible();
        let listen = self
            .info
            .as_ref()
            .map(|i| i.listen.clone())
            .unwrap_or_default();
        let (name, under) = self
            .info
            .as_ref()
            .and_then(this_pc_card)
            .unwrap_or_else(|| ("This PC".to_owned(), String::new()));
        // The firewall's rules say that nobody gets through.
        let blocked = (self.firewall.closed.as_ref()).is_some_and(|c| c.sure && c.listening);
        let help = if visible && (listen.starts_with("127.") || listen.starts_with("[::1]")) {
            format!(
                "Only programs on this PC can reach it (listening on {listen}). Let other PCs \
                 reach it in Settings, under Network."
            )
        } else if blocked {
            format!("Listening on {listen}.")
        } else if visible {
            format!("Other PCs find this one and can copy its exports. Listening on {listen}.")
        } else {
            "Other PCs cannot find this one or copy from it. It can still copy from them."
                .to_owned()
        };
        let loopback = visible && self.is_loopback_only();
        let dim = theme.muted_foreground;
        let sem = crate::palette::semantic(cx);
        let editing = self.editing == Some(Editing::Name);
        let (state, state_color) = match (visible, loopback) {
            (true, false) if blocked => ("Blocked by the firewall", sem.attention),
            (true, true) => ("Visible to this PC only", sem.attention),
            (true, false) => ("Visible", sem.done),
            (false, _) => ("Hidden", sem.idle),
        };
        let state = h_flex()
            .id("this-pc-state")
            .test_support()
            .aria_label(state)
            .flex_none()
            .gap_1p5()
            .child(div().flex_none().size_2().rounded_full().bg(state_color))
            .child(state);
        let name_row = h_flex().gap_2().min_w_0().map(|this| {
            if editing {
                this.child(
                    div().w(px(200.)).child(
                        Input::new(&self.edit_input)
                            .id("this-pc-name-input")
                            .small(),
                    ),
                )
                .child(
                    div()
                        .text_color(dim)
                        .child("Enter saves; empty uses its two words"),
                )
            } else {
                this.child(div().max_w(px(260.)).truncate().child(name))
                    .when(self.settings.is_some(), |this| {
                        this.child(
                            Button::new("this-pc-rename")
                                .small()
                                .label("Rename…")
                                .tooltip("The name other PCs see for this one")
                                .disabled(self.saving_receive)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.start_edit(Editing::Name, window, cx);
                                })),
                        )
                    })
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_xs()
                            .text_color(dim)
                            .child(under),
                    )
            }
        });
        let network_row = h_flex()
            .gap_3()
            .min_w_0()
            .child(
                div().flex_none().child(
                    Checkbox::new("visible-switch")
                        .label("Visible on the network")
                        .checked(visible)
                        .disabled(self.switching)
                        .on_click(cx.listener(|this, checked: &bool, window, cx| {
                            this.set_visible(*checked, window, cx);
                        })),
                ),
            )
            .child(
                div()
                    .id("visible-help")
                    .test_support()
                    .min_w_0()
                    .text_xs()
                    .text_color(dim)
                    // Visible in name only: say so in the warning color.
                    .when(loopback, |this| this.text_color(sem.attention))
                    .child(help),
            )
            .when(loopback, |this| {
                this.child(
                    Button::new("visible-fix")
                        .xsmall()
                        .label("Network settings…")
                        .on_click(cx.listener(|_, _, _, cx| cx.emit(RemoteEvent::OpenSettings))),
                )
            });
        let opened = self.firewall.opened.clone().map(|text| {
            h_flex()
                .id("firewall-opened")
                .test_support()
                .gap_1()
                .text_xs()
                .text_color(dim)
                .child(Icon::new(IconName::Check).xsmall().text_color(sem.done))
                .child(text)
                .into_any_element()
        });
        let firewall_row = self
            .firewall_notice("firewall", &cx.weak_entity(), cx)
            .or(opened);
        let receive_row = self.receive().map(|(folder, ask)| {
            let folder = if folder.trim().is_empty() {
                "Downloads\\gannet".to_owned()
            } else {
                folder
            };
            h_flex()
                .id("receive-settings")
                .test_support()
                .gap_2()
                .min_w_0()
                .child(
                    div()
                        .id("receive-folder")
                        .min_w_0()
                        .truncate()
                        .tooltip({
                            let whole = format!("{folder}, in a folder for each device");
                            move |window, cx| Tooltip::new(whole.clone()).build(window, cx)
                        })
                        .child(crate::model::fit_path(&folder, 60)),
                )
                .child(
                    Button::new("receive-browse")
                        .small()
                        .label("Change…")
                        .disabled(self.saving_receive)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.browse_receive(window, cx);
                        })),
                )
                .child(
                    Checkbox::new("receive-ask")
                        .label("Ask every time")
                        .tooltip(
                            "You pick the folder when you accept a transfer. \
                             Otherwise all go to the same one.",
                        )
                        .checked(ask)
                        .disabled(self.saving_receive)
                        .on_click(cx.listener(|this, checked: &bool, window, cx| {
                            let on = *checked;
                            this.save_receive(move |s| s.ask_receive_folder = on, window, cx);
                        })),
                )
        });
        let encrypt_row = self.encrypts().map(|on| {
            let help = "Off: copies are encrypted only if the other PC wants it";
            h_flex()
                .id("encrypt-settings")
                .test_support()
                .gap_2()
                .min_w_0()
                .child(
                    Checkbox::new("encrypt")
                        .label("Only copy encrypted")
                        .tooltip(
                            "Nobody on the network can read what is copied between this PC \
                             and others.",
                        )
                        .checked(on)
                        .disabled(self.saving_receive)
                        .on_click(cx.listener(|this, checked: &bool, window, cx| {
                            let on = *checked;
                            this.save_settings(
                                SaveSlot::Encrypt,
                                move |s| s.encrypt = Some(on),
                                window,
                                cx,
                            );
                        })),
                )
                .when(!on, |this| {
                    this.child(
                        div()
                            .id("encrypt-help")
                            .test_support()
                            .aria_label(help)
                            .min_w_0()
                            .text_xs()
                            .text_color(dim)
                            .child(help),
                    )
                })
        });
        let body = v_flex()
            .px_2()
            .py_1()
            .child(setting("Name", name_row, cx))
            .child(setting("Network", network_row, cx))
            .children(firewall_row.map(|row| setting("Firewall", row, cx)))
            .children(encrypt_row.map(|row| setting("Encryption", row, cx)))
            .children(receive_row.map(|row| setting("Received files", row, cx)))
            .when_some(self.name_error.clone(), |this, e| {
                this.child(field_error("this-pc-name-error", e, cx))
            })
            .when_some(self.switch_error.clone(), |this, e| {
                this.child(field_error(
                    "visible-error",
                    format!("Couldn't change this: {e}."),
                    cx,
                ))
            })
            .when_some(self.encrypt_error.clone(), |this, e| {
                this.child(field_error("encrypt-error", e, cx))
            })
            .when_some(self.receive_error.clone(), |this, e| {
                this.child(field_error("receive-error", e, cx))
            });
        section(
            "this-pc",
            Asset::Monitor,
            "This PC",
            "How other PCs see this one, and where the files they send go.",
            state,
            body,
            cx,
        )
    }

    fn render_devices(&self, width: f32, cx: &Context<'_, Self>) -> AnyElement {
        let theme = cx.theme();
        let rows = self.rows();
        let visible = self.is_visible();
        let discovery_error = self
            .devices
            .as_ref()
            .map(|d| d.discovery_error.clone())
            .filter(|e| !e.is_empty());
        let empty = if self.devices.is_none() {
            "This agent does not look for other PCs yet; update gannet-agent."
        } else {
            "No other PCs found. PCs on this subnet appear here while they are visible."
        };
        let columns = Columns::fitting(width);
        let head = |text: &'static str| div().flex_none().child(text);
        let (trusted, nearby): (Vec<_>, Vec<_>) = rows.into_iter().partition(|r| r.trusted);
        let add = div().flex_none().when(!self.adding_open, |this| {
            this.child(
                Button::new("add-device-open")
                    .small()
                    .label("Add by address…")
                    .tooltip("For a PC on another subnet or over a VPN")
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.adding_open = true;
                        this.address.update(cx, |i, cx| i.focus(window, cx));
                        cx.notify();
                    })),
            )
        });
        let both = !trusted.is_empty() && !nearby.is_empty();
        let group = |id: &'static str, title: &str, help: &'static str, rows: Vec<DeviceRow>| {
            let title = format!("{title} \u{b7} {}", rows.len());
            (!rows.is_empty()).then(|| {
                v_flex() // The table's headings end in a line of their own.
                    .when(both && id == "devices-nearby", |this| {
                        this.border_t_1().border_color(theme.border)
                    })
                    .child(group_head(id, title, help, cx))
                    .children(
                        rows.into_iter()
                            .enumerate()
                            .map(|(ix, r)| self.render_row(ix, r, visible, columns, cx)),
                    )
            })
        };
        let body = v_flex()
            .when(self.adding_open, |this| {
                this.child(div().px_2().py_1p5().child(self.render_add_address(cx)))
            })
            .when_some(discovery_error, |this, e| {
                this.child(
                    div()
                        .px_2()
                        .py_1()
                        .text_xs()
                        .text_color(theme.warning)
                        .child(format!("Not looking on the network: {e}")),
                )
            })
            .child(if trusted.is_empty() && nearby.is_empty() {
                div()
                    .p_2()
                    .text_color(theme.muted_foreground)
                    .child(empty)
                    .into_any_element()
            } else {
                v_flex()
                    .child(
                        table_head(cx)
                            .child(div().flex_none().w(MARK))
                            .child(div().flex_1().min_w_0().child("Name"))
                            .when(columns.system, |t| t.child(head("System").w(SYSTEM)))
                            .when(columns.address, |t| t.child(head("Address").w(ADDRESS)))
                            .child(div().flex_1().min_w_0().child("Shares with this PC"))
                            .child(head("Accept from it").w(TRUST))
                            .child(div().flex_none().w(ACTIONS)),
                    )
                    .children(group(
                        "devices-trusted",
                        "Trusted",
                        "Paired with this PC. What they send lands without asking, unless set to ask.",
                        trusted,
                    ))
                    .children(group(
                        "devices-nearby",
                        "Nearby",
                        "On this network, or added by address. You accept what they send first.",
                        nearby,
                    ))
                    .into_any_element()
            });
        section(
            "devices",
            Asset::Network,
            "Devices",
            "Other PCs to send to or copy from. Files dropped onto one are sent to it at once.",
            add,
            body,
            cx,
        )
    }
}

/// The width of the labels in This PC.
const SETTING: gpui_kit::Pixels = px(110.);
/// The widths of the tables on this page.
const MARK: gpui_kit::Pixels = px(24.);
const SYSTEM: gpui_kit::Pixels = px(84.);
const ADDRESS: gpui_kit::Pixels = px(150.);
const TRUST: gpui_kit::Pixels = px(120.);
const ACTIONS: gpui_kit::Pixels = px(200.);

/// The columns of the devices a window has room for.
#[derive(Clone, Copy)]
struct Columns {
    system: bool,
    address: bool,
}

impl Columns {
    fn fitting(width: f32) -> Self {
        Self {
            system: width >= 760.,
            address: width >= 960.,
        }
    }
}

/// One of the page's parts: a box with a band on top that says what it is
/// for, with its command or state on the right.
fn section(
    id: &'static str,
    icon: Asset,
    title: &'static str,
    help: &'static str,
    end: impl IntoElement,
    body: impl IntoElement,
    cx: &gpui_kit::App,
) -> AnyElement {
    let theme = cx.theme();
    v_flex()
        .id(id)
        .test_support()
        .flex_none()
        .border_1()
        .border_color(theme.border)
        .child(
            h_flex()
                .h(px(32.))
                .px_2()
                .gap_2()
                .bg(theme.muted)
                .border_b_1()
                .border_color(theme.border)
                .child(Icon::new(icon).small().flex_none())
                .child(div().flex_none().font_semibold().child(title))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(help),
                )
                .child(end),
        )
        .child(body)
        .into_any_element()
}

/// A setting of this PC: what it is about, then its value and controls.
fn setting(label: &'static str, value: impl IntoElement, cx: &gpui_kit::App) -> gpui_kit::Div {
    h_flex()
        .min_h(px(30.))
        .gap_2()
        .child(
            div()
                .flex_none()
                .w(SETTING)
                .text_color(cx.theme().muted_foreground)
                .child(label),
        )
        .child(div().flex_1().min_w_0().child(value))
}

/// The line above a group of devices.
fn group_head(
    id: &'static str,
    title: String,
    help: &'static str,
    cx: &gpui_kit::App,
) -> impl IntoElement + use<> {
    let theme = cx.theme();
    h_flex()
        .id(id)
        .test_support()
        .h(px(26.))
        .px_2()
        .gap_3()
        .bg(theme.group_box)
        .border_b_1()
        .border_color(theme.border)
        .child(div().flex_none().font_medium().child(title))
        .child(
            div()
                .min_w_0()
                .truncate()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(help),
        )
}

/// The headings of a table on this page.
fn table_head(cx: &gpui_kit::App) -> gpui_kit::Div {
    let theme = cx.theme();
    h_flex()
        .h(px(24.))
        .px_2()
        .gap_2()
        .border_b_1()
        .border_color(theme.border)
        .text_color(theme.table_head_foreground)
}

/// A row of a table on this page.
fn table_row(id: String, ix: usize, cx: &gpui_kit::App) -> gpui_kit::Stateful<gpui_kit::Div> {
    let theme = cx.theme();
    h_flex()
        .id(SharedString::from(id))
        .min_h(px(30.))
        .px_2()
        .gap_2()
        .when(ix % 2 == 1, |this| this.bg(theme.table_even))
}

impl RemoteView {
    /// The address field, while a device is being added by hand.
    fn render_add_address(&self, cx: &Context<'_, Self>) -> AnyElement {
        v_flex()
            .gap_1()
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        div()
                            .w(px(320.))
                            .child(Input::new(&self.address).id("add-address").small()),
                    )
                    .child(
                        Button::new("add-device-cancel")
                            .small()
                            .ghost()
                            .label("Cancel")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.adding_open = false;
                                this.add_error = None;
                                this.address
                                    .update(cx, |i, cx| i.set_value(String::new(), window, cx));
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("add-device")
                            .small()
                            .outline()
                            .label("Add")
                            .loading(self.adding)
                            .disabled(self.adding)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.add_device(window, cx);
                            })),
                    ),
            )
            .when_some(self.add_error.clone(), |this, e| {
                this.child(field_error("add-address-error", e, cx))
            })
            .into_any_element()
    }

    /// One PC: its name and how it is reached, Send…, Trust… and its menu.
    fn render_row(
        &self,
        ix: usize,
        r: DeviceRow,
        visible: bool,
        columns: Columns,
        cx: &Context<'_, Self>,
    ) -> gpui_kit::AnyElement {
        let theme = cx.theme();
        let remove = r.added_address.clone();
        // Send… works while this PC is hidden too: its card offers to make
        // it visible. A drop sends at once, so it needs that first.
        let can_drop = visible && r.cannot_send.is_none();
        let dropped = r.clone();
        let dim = theme.muted_foreground;
        let shares = match (&r.away, r.exports_state) {
            (Some(away), _) => away.clone(),
            (None, 0) => "Asking…".to_owned(),
            (None, 1) if r.exports.is_empty() => "Nothing".to_owned(),
            (None, 1) => r.exports.join(", "),
            (None, _) => "Can't be reached".to_owned(),
        };
        let why = r.exports_error.clone();
        table_row(format!("device-{}", r.key), ix, cx)
            .when(can_drop, |row| {
                row.drag_over::<ExternalPaths>(|style, _, _, cx| style.bg(cx.theme().drop_target))
                    .on_drop(cx.listener(move |this, paths: &ExternalPaths, window, cx| {
                        this.send_paths(&dropped, paths.paths().to_vec(), window, cx);
                    }))
            })
            .child(
                h_flex()
                    .flex_none()
                    .w(MARK)
                    .justify_center()
                    .child(crate::ui::online_dot(r.found, cx)),
            )
            .child(
                h_flex()
                    .id(SharedString::from(format!("device-name-{}", r.key)))
                    .when(!r.addresses.is_empty(), |this| {
                        let at = SharedString::from(r.addresses.clone());
                        this.tooltip(move |window, cx| Tooltip::new(at.clone()).build(window, cx))
                    })
                    .flex_1()
                    .min_w_0()
                    .gap_2()
                    .child(
                        div()
                            .flex_none()
                            .max_w_3_4()
                            .truncate()
                            .child(r.name.clone()),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_xs()
                            .text_color(dim)
                            .child(r.detail.clone()),
                    ),
            )
            .when(columns.system, |this| {
                this.child(div().flex_none().w(SYSTEM).text_color(dim).child(r.system))
            })
            .when(columns.address, |this| {
                this.child(
                    div()
                        .flex_none()
                        .w(ADDRESS)
                        .truncate()
                        .text_color(dim)
                        .child(r.addresses.clone()),
                )
            })
            .child(
                div()
                    .id(SharedString::from(format!("device-shares-{}", r.key)))
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_color(dim)
                    .when(!why.is_empty(), |this| {
                        this.tooltip(move |window, cx| Tooltip::new(why.clone()).build(window, cx))
                    })
                    .child(shares),
            )
            .child(h_flex().flex_none().w(TRUST).map(|this| {
                if r.trusted {
                    this.child(self.accept_control(&r, cx))
                } else if r.can_pair {
                    let row = r.clone();
                    let busy = self.busy.contains(&format!("pair-{}", r.key))
                        || self
                            .pairings()
                            .iter()
                            .any(|p| p.waiting && !p.incoming && p.fingerprint == r.fingerprint);
                    this.child(
                        Button::new(SharedString::from(format!("trust-{}", r.key)))
                            .small()
                            .label("Trust…")
                            .disabled(busy)
                            .tooltip(
                                "It asks each time now. Pair with this PC to take its files \
                                 without asking; both show a code to check",
                            )
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.pair(&row, window, cx);
                            })),
                    )
                } else {
                    this
                }
            }))
            .child(
                h_flex()
                    .flex_none()
                    .w(ACTIONS)
                    .justify_end()
                    .gap_1()
                    .child(self.copy_from_button(&r, cx))
                    .child(self.send_button(&r, cx))
                    .child(div().flex_none().w(px(26.)).map(|this| {
                        if r.trusted {
                            this.child(self.row_menu(&r, cx))
                        } else if let Some(address) = remove {
                            this.child(
                                Button::new(SharedString::from(format!("remove-device-{}", r.key)))
                                    .small()
                                    .ghost()
                                    .icon(IconName::Close)
                                    .tooltip("Forget this device")
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.remove_device(address.clone(), window, cx);
                                    })),
                            )
                        } else {
                            this
                        }
                    })),
            )
            .into_any_element()
    }
}

impl RemoteView {
    /// What this PC shares: add a folder, rename one, point it elsewhere,
    /// choose who sees it, stop sharing it. Each change saves at once.
    fn render_exports(&self, cx: &Context<'_, Self>) -> AnyElement {
        use gannet_api::v1::ExportAudience;
        let theme = cx.theme();
        let in_effect = self
            .info
            .as_ref()
            .map(|i| i.exports.clone())
            .unwrap_or_default();
        // The file's exports once read; until then, those in effect.
        let editable = self.settings.is_some();
        let exports = self
            .exports()
            .map(<[_]>::to_vec)
            .unwrap_or_else(|| in_effect.clone());
        // Exports given on the agent's command line apply this run instead.
        let from_cli = editable
            && !in_effect.is_empty()
            && in_effect
                .iter()
                .map(|e| &e.name)
                .ne(exports.iter().map(|e| &e.name));
        let audience = |a: i32| match ExportAudience::try_from(a) {
            Ok(ExportAudience::ExportAnyone) => "Everyone",
            Ok(ExportAudience::ExportDevices) => "Chosen PCs",
            _ => "Trusted PCs",
        };
        let view = cx.entity().downgrade();
        let add = Button::new("add-export")
            .small()
            .label("Add folder…")
            .disabled(!editable || self.saving_receive)
            .on_click(cx.listener(|this, _, window, cx| this.add_export(window, cx)));
        // Known to be hidden, not just not heard of yet.
        let hidden = self.info.is_some() && !self.is_visible();
        let body = v_flex()
            .when(!exports.is_empty(), |this| {
                this.child(
                    table_head(cx)
                        .child(div().flex_none().w(MARK))
                        .child(div().flex_none().w(EXPORT_NAME).child("Name"))
                        .child(div().flex_1().min_w_0().child("Folder"))
                        .child(div().flex_none().w(TRUST).child("Who can copy it"))
                        .child(div().flex_none().w(EXPORT_ACTIONS)),
                )
            })
            .when(exports.is_empty(), |this| {
                this.child(
                    div()
                        .p_2()
                        .text_color(theme.muted_foreground)
                        .child("No folders shared. Other PCs can still send to this one."),
                )
            })
            .children(exports.into_iter().enumerate().map(|(ix, e)| {
                let current = e.audience;
                let (who_view, menu_view) = (view.clone(), view.clone());
                let row = table_row(format!("export-row-{ix}"), ix, cx).child(
                    h_flex().flex_none().w(MARK).justify_center().child(
                        Icon::new(IconName::Folder)
                            .small()
                            .text_color(theme.muted_foreground),
                    ),
                );
                let folder = e.path.clone();
                if self.editing == Some(Editing::Export(ix)) {
                    return row
                        .child(
                            div().w(px(320.)).child(
                                Input::new(&self.edit_input)
                                    .id(SharedString::from(format!("export-name-input-{ix}")))
                                    .small(),
                            ),
                        )
                        .into_any_element();
                }
                row.child(
                    div()
                        .flex_none()
                        .w(EXPORT_NAME)
                        .truncate()
                        .child(e.name.clone()),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_color(theme.muted_foreground)
                        .child(e.path.clone()),
                )
                .child(
                    div().flex_none().w(TRUST).child(
                        Button::new(SharedString::from(format!("export-who-{ix}")))
                            .small()
                            .dropdown_caret(true)
                            .label(audience(current))
                            .tooltip("Who may see and copy this folder")
                            .disabled(!editable || self.saving_receive)
                            .dropdown_menu(move |menu, _, _| {
                                let pick = |a: ExportAudience| {
                                    let view = who_view.clone();
                                    move |_: &gpui_kit::ClickEvent,
                                      window: &mut Window,
                                      cx: &mut gpui_kit::App| {
                                    let _ = view.update(cx, |this, cx| {
                                        this.change_export(
                                            ix,
                                            Some(Box::new(move |e| e.audience = a as i32)),
                                            window,
                                            cx,
                                        );
                                    });
                                }
                                };
                                let anyone = current == ExportAudience::ExportAnyone as i32;
                                menu.item(
                                    PopupMenuItem::new("Everyone on the network")
                                        .checked(anyone)
                                        .on_click(pick(ExportAudience::ExportAnyone)),
                                )
                                .item(
                                    PopupMenuItem::new("Trusted PCs only")
                                        .checked(!anyone)
                                        .on_click(pick(ExportAudience::ExportTrusted)),
                                )
                            }),
                    ),
                )
                .child(
                    h_flex()
                        .flex_none()
                        .w(EXPORT_ACTIONS)
                        .justify_end()
                        .gap_1()
                        .child(
                            Button::new(SharedString::from(format!("export-open-{ix}")))
                                .small()
                                .label("Open folder")
                                .on_click(move |_, _, cx| {
                                    cx.open_with_system(std::path::Path::new(&folder));
                                }),
                        )
                        .child(
                            Button::new(SharedString::from(format!("export-more-{ix}")))
                                .small()
                                .ghost()
                                .icon(IconName::Ellipsis)
                                .tooltip("More")
                                .disabled(!editable || self.saving_receive)
                                .dropdown_menu(move |menu, _, _| {
                                    let (a, b, c) =
                                        (menu_view.clone(), menu_view.clone(), menu_view.clone());
                                    menu.item(PopupMenuItem::new("Rename").on_click(
                                        move |_, window, cx| {
                                            let _ = a.update(cx, |this, cx| {
                                                this.start_edit(Editing::Export(ix), window, cx);
                                            });
                                        },
                                    ))
                                    .item(PopupMenuItem::new("Change folder…").on_click(
                                        move |_, window, cx| {
                                            let _ = b.update(cx, |this, cx| {
                                                this.browse_export(ix, window, cx)
                                            });
                                        },
                                    ))
                                    .separator()
                                    .item(
                                        PopupMenuItem::new("Stop sharing").danger().on_click(
                                            move |_, window, cx| {
                                                let _ = c.update(cx, |this, cx| {
                                                    this.change_export(ix, None, window, cx);
                                                });
                                            },
                                        ),
                                    )
                                }),
                        ),
                )
                .into_any_element()
            }))
            .when(from_cli, |this| {
                this.child(
                    div()
                        .px_2()
                        .py_1()
                        .text_xs()
                        .text_color(crate::palette::semantic(cx).attention)
                        .child(format!(
                            "This run shares {} instead, as given on the agent's command line.",
                            in_effect
                                .iter()
                                .map(|e| e.name.as_str())
                                .collect::<Vec<_>>()
                                .join(", ")
                        )),
                )
            })
            .when_some(self.exports_note.clone(), |this, note| {
                this.child(
                    div()
                        .px_2()
                        .py_1()
                        .child(field_error("exports-note", note, cx)),
                )
            });
        section(
            "this-pc-exports",
            Asset::FolderUp,
            "Exports",
            if hidden {
                "Folders on this PC that other PCs can copy from once it is visible."
            } else {
                "Folders on this PC that other PCs can copy from."
            },
            add,
            body,
            cx,
        )
    }
}

/// The widths of the exports table.
const EXPORT_NAME: gpui_kit::Pixels = px(180.);
const EXPORT_ACTIONS: gpui_kit::Pixels = px(130.);

impl RemoteView {
    /// A PC's other commands: Copy from…, and for a trusted PC whether to
    /// ask before receiving and Stop trusting.
    /// For a trusted device: take what it sends without asking, or ask.
    fn accept_control(&self, r: &DeviceRow, cx: &Context<'_, Self>) -> AnyElement {
        let view = cx.entity().downgrade();
        let (fp, name, asks) = (r.fingerprint.clone(), r.name.clone(), r.asks);
        let busy = self.busy.contains(&format!("ask-{fp}"));
        Button::new(SharedString::from(format!("accept-{}", r.key)))
            .small()
            .label(if asks { "Ask first" } else { "Always" })
            .dropdown_caret(true)
            .disabled(busy)
            .dropdown_menu(move |menu, _, _| {
                let (always, ask) = (view.clone(), view.clone());
                let (fp1, fp2, n1, n2) = (fp.clone(), fp.clone(), name.clone(), name.clone());
                menu.item(
                    PopupMenuItem::new("Always: take what it sends")
                        .checked(!asks)
                        .on_click(move |_, window, cx| {
                            let (fp, name) = (fp1.clone(), n1.clone());
                            let _ = always.update(cx, |v, cx| {
                                v.trust_command(
                                    format!("ask-{fp}"),
                                    TrustCommand::Ask(fp, false),
                                    format!("change how {name}'s transfers are taken"),
                                    window,
                                    cx,
                                );
                            });
                        }),
                )
                .item(
                    PopupMenuItem::new("Ask: accept each transfer")
                        .checked(asks)
                        .on_click(move |_, window, cx| {
                            let (fp, name) = (fp2.clone(), n2.clone());
                            let _ = ask.update(cx, |v, cx| {
                                v.trust_command(
                                    format!("ask-{fp}"),
                                    TrustCommand::Ask(fp, true),
                                    format!("change how {name}'s transfers are taken"),
                                    window,
                                    cx,
                                );
                            });
                        }),
                )
            })
            .into_any_element()
    }

    /// Send…: a new transfer with this device as its target.
    fn send_button(&self, r: &DeviceRow, cx: &Context<'_, Self>) -> impl IntoElement + use<> {
        let target = crate::copy_form::SendTarget {
            name: r.name.clone(),
            address: r.send_to.clone().unwrap_or_default(),
            fingerprint: r.fingerprint.clone(),
        };
        let why_not = r
            .cannot_send
            .or(r.send_to.is_none().then_some("Not on the network now"));
        Button::new(SharedString::from(format!("send-{}", r.key)))
            .small()
            .label("Send…")
            .disabled(why_not.is_some())
            .tooltip(why_not.unwrap_or("Send files or folders to this device"))
            .on_click(cx.listener(move |_, _, _, cx| {
                cx.emit(RemoteEvent::SendTo(target.clone()));
            }))
    }

    /// Copy from…: a new transfer with this device as its source.
    fn copy_from_button(&self, r: &DeviceRow, cx: &Context<'_, Self>) -> impl IntoElement + use<> {
        let address = r.send_to.clone();
        let why_not = match (&address, r.exports_state) {
            (None, _) => Some("Not on the network now"),
            (_, 1) if r.exports.is_empty() => Some("It shares no folder with this PC"),
            _ => None,
        };
        Button::new(SharedString::from(format!("copy-from-{}", r.key)))
            .small()
            .label("Copy from…")
            .disabled(why_not.is_some())
            .tooltip(why_not.unwrap_or("Copy a folder it shares to this PC"))
            .on_click(cx.listener(move |_, _, _, cx| {
                if let Some(a) = address.clone() {
                    cx.emit(RemoteEvent::CopyFrom(a));
                }
            }))
    }

    /// A trusted device's other command.
    fn row_menu(&self, r: &DeviceRow, cx: &Context<'_, Self>) -> AnyElement {
        let view = cx.entity().downgrade();
        let row = r.clone();
        let remove = r.added_address.clone();
        Button::new(SharedString::from(format!("more-{}", r.key)))
            .small()
            .ghost()
            .icon(IconName::Ellipsis)
            .tooltip("More")
            .dropdown_menu(move |menu, _, _| {
                let untrust_view = view.clone();
                let (fp2, name2) = (row.fingerprint.clone(), row.name.clone());
                menu.when_some(remove.clone(), |menu, address| {
                    let view = view.clone();
                    menu.item(PopupMenuItem::new("Forget its address").on_click(
                        move |_, window, cx| {
                            let address = address.clone();
                            let _ = view.update(cx, |v, cx| v.remove_device(address, window, cx));
                        },
                    ))
                })
                .item(PopupMenuItem::new("Stop trusting").danger().on_click(
                    move |_, window, cx| {
                        let (fp, name) = (fp2.clone(), name2.clone());
                        let _ = untrust_view.update(cx, |v, cx| {
                            v.trust_command(
                                format!("untrust-{fp}"),
                                TrustCommand::Untrust(fp),
                                format!("stop trusting {name}"),
                                window,
                                cx,
                            );
                        });
                    },
                ))
            })
            .into_any_element()
    }

    /// Requests to pair, and pairings this PC is making.
    fn render_pairings(&self, cx: &Context<'_, Self>) -> Option<AnyElement> {
        let cards = self.pairings();
        if cards.is_empty() {
            return None;
        }
        let theme = cx.theme();
        Some(
            v_flex()
                .gap_2()
                .children(cards.into_iter().map(|c| {
                    let busy = self.busy.contains(&format!("answer-{}", c.fingerprint));
                    let (title, body) = match (&c.failed, c.incoming) {
                        (Some(why), _) => (
                            format!("{} was not paired", c.who),
                            sentence_case(why),
                        ),
                        (None, true) => (
                            format!("{} asks to trust this PC", c.who),
                            format!(
                                "Check that {} shows {} before you accept. Trusted PCs see the exports for trusted PCs, and what they send lands without asking.",
                                c.who, c.code
                            ),
                        ),
                        (None, false) if c.code.is_empty() => (
                            format!("Asking {} to trust this PC…", c.who),
                            "Connecting.".to_owned(),
                        ),
                        (None, false) => (
                            format!("Asking {} to trust this PC", c.who),
                            format!("Check that it shows {} and accept there.", c.code),
                        ),
                    };
                    let (yes, no, seen) = (c.clone(), c.clone(), c.id.clone());
                    v_flex()
                        .id(SharedString::from(format!("pairing-{}", c.id)))
                        .gap_2()
                        .p_2()
                        .bg(crate::palette::semantic(cx).track)
                        .border_1()
                        .border_color(if c.failed.is_some() {
                            theme.danger
                        } else {
                            theme.primary
                        })
                        .child(
                            h_flex()
                                .gap_3()
                                .items_start()
                                .child(
                                    v_flex()
                                        .flex_1()
                                        .min_w_0()
                                        .gap_0p5()
                                        .child(div().child(title))
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(theme.muted_foreground)
                                                .child(body),
                                        ),
                                )
                                .when(c.waiting && !c.code.is_empty(), |this| {
                                    this.child(
                                        div()
                                            .flex_none()
                                            .text_xl()
                                            .font_semibold()
                                            .child(c.code.clone()),
                                    )
                                }),
                        )
                        .when(c.incoming && c.waiting, |this| {
                            this.child(
                                h_flex()
                                    .gap_2()
                                    .child(
                                        Button::new(SharedString::from(format!(
                                            "pair-accept-{}",
                                            c.id
                                        )))
                                        .small()
                                        .primary()
                                        .label("Accept")
                                        .loading(busy)
                                        .disabled(busy)
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.trust_command(
                                                format!("answer-{}", yes.fingerprint),
                                                TrustCommand::Answer(yes.fingerprint.clone(), true),
                                                format!("accept {}", yes.who),
                                                window,
                                                cx,
                                            );
                                        })),
                                    )
                                    .child(
                                        Button::new(SharedString::from(format!(
                                            "pair-decline-{}",
                                            c.id
                                        )))
                                        .small()
                                        .ghost()
                                        .label("Decline")
                                        .disabled(busy)
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.trust_command(
                                                format!("answer-{}", no.fingerprint),
                                                TrustCommand::Answer(no.fingerprint.clone(), false),
                                                format!("decline {}", no.who),
                                                window,
                                                cx,
                                            );
                                        })),
                                    ),
                            )
                        })
                        .when(c.failed.is_some(), |this| {
                            this.child(
                                h_flex().child(
                                    Button::new(SharedString::from(format!(
                                        "pair-dismiss-{}",
                                        c.id
                                    )))
                                    .small()
                                    .ghost()
                                    .label("Dismiss")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.dismissed.insert(seen.clone());
                                        cx.notify();
                                    })),
                                ),
                            )
                        })
                }))
                .into_any_element(),
        )
    }
}

impl Render for RemoteView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        let pairings = self.render_pairings(cx);
        let width = f32::from(crate::ui::content_size(window).width);
        v_flex()
            .id("remote")
            .size_full()
            .gap_3()
            .p_2()
            .overflow_y_scroll()
            .text_sm()
            .child(self.render_this_pc(cx))
            .when_some(self.notice.clone(), |this, n| {
                this.child(field_error("remote-notice", n, cx))
            })
            .children(pairings)
            .child(self.render_devices(width, cx))
            .child(self.render_exports(cx))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_rows_say_who_and_how_they_are_reached() {
        let list = DeviceList {
            devices: vec![
                Device {
                    name: "Scanner room".into(),
                    words: "Able Cherry".into(),
                    fingerprint: format!("0013{}", "7f3a".repeat(15)),
                    addresses: vec!["10.0.0.5:7700".into()],
                    os: "windows".into(),
                    discovered: true,
                    ..Default::default()
                },
                Device {
                    name: "pc2:7700".into(),
                    addresses: vec!["pc2:7700".into()],
                    added: true,
                    added_address: "pc2:7700".into(),
                    ..Default::default()
                },
                // Over a VPN: not found, but it answers.
                Device {
                    name: "Home PC".into(),
                    fingerprint: "ab".repeat(32),
                    addresses: vec!["192.0.2.5:7700".into()],
                    protocol_version: 11,
                    answers: true,
                    added: true,
                    added_address: "home:7700".into(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let rows = device_rows(&list);
        assert_eq!(rows[0].detail, "Able Cherry \u{b7} 7f3a");
        assert_eq!((rows[0].system, &rows[0].away), ("Windows", &None));
        assert!(rows[0].found && !rows[0].added);
        assert_eq!(rows[0].added_address, None);
        assert_eq!(rows[1].away.as_deref(), Some("Not seen on the network"));
        assert_eq!(rows[1].added_address.as_deref(), Some("pc2:7700"));
        assert_eq!(rows[1].key, "addr-pc2:7700");
        let home = &rows[2];
        assert!(home.found && home.can_pair);
        assert_eq!((&home.away, home.cannot_send), (&None, None));
        assert_eq!(home.added_address.as_deref(), Some("home:7700"));
    }

    #[test]
    fn only_a_pc_that_can_take_files_gets_send() {
        let d = |fp: &str, protocol| Device {
            name: "x".into(),
            fingerprint: fp.into(),
            addresses: vec!["127.0.0.1:7700".into(), "10.0.0.5:7700".into()],
            protocol_version: protocol,
            ..Default::default()
        };
        let fp = "ab".repeat(32);
        let ok = row(&d(&fp, 8));
        assert_eq!(ok.cannot_send, None);
        assert_eq!(ok.send_to.as_deref(), Some("10.0.0.5:7700"));
        assert!(row(&d(&fp, 7)).cannot_send.unwrap().contains("too old"));
        assert!(row(&d("", 0)).cannot_send.is_some());
    }

    #[test]
    fn offers_and_sent_drops_say_what_and_how_it_went() {
        use gannet_api::v1::{IncomingOffer, SentDrop};
        assert_eq!(
            what_it_is("reel1", true, 2, 3_000_000),
            "reel1 \u{b7} folder \u{b7} 2 files \u{b7} 3.0 MB"
        );
        assert_eq!(
            what_it_is("a.mov", false, 1, 5),
            "a.mov \u{b7} 1 file \u{b7} 5 B"
        );
        assert_eq!(what_it_is("a.mov", false, 0, 0), "a.mov");
        let list = DropList {
            offers: vec![
                IncomingOffer {
                    id: 1,
                    name: "Edit bay".into(),
                    item: "x".into(),
                    state: OfferState::OfferWaiting as i32,
                    error: "cannot connect".into(),
                    ..Default::default()
                },
                IncomingOffer {
                    id: 2,
                    state: OfferState::OfferAccepted as i32,
                    ..Default::default()
                },
            ],
            sent: vec![
                SentDrop {
                    token: "a".into(),
                    state: DropState::DropFailed as i32,
                    detail: "refused".into(),
                    ..Default::default()
                },
                SentDrop {
                    token: "b".into(),
                    state: DropState::DropCopying as i32,
                    ..Default::default()
                },
            ],
        };
        let cards = offer_cards(&list);
        assert_eq!(cards.len(), 1, "answered offers leave the cards");
        assert_eq!(cards[0].error, "cannot connect");
        let sent = sent_rows(&list);
        assert_eq!(sent[0].state, "Not sent: refused");
        assert!(sent[0].bad && !sent[0].live);
        assert_eq!(sent[1].state, "Being copied");
        assert!(sent[1].live);
    }

    /// A trusted PC that is not on the network still has a row: it can be
    /// seen, and stopped trusting, but nothing can be sent to it.
    #[test]
    fn an_offline_trusted_pc_keeps_a_row() {
        let d = gannet_api::v1::TrustedDevice {
            fingerprint: "ab".repeat(32),
            name: "Edit bay".into(),
            words: "Amber Heron".into(),
            ask_before_receiving: true,
            ..Default::default()
        };
        let r = offline_trusted_row(&d);
        assert_eq!(r.name, "Edit bay");
        assert!(r.trusted && !r.found && !r.can_pair && r.asks);
        assert!(r.detail.starts_with("Amber Heron"));
        assert_eq!(r.away.as_deref(), Some("Not on the network now"));
        assert_eq!(r.cannot_send, Some("Not on the network now"));
    }

    #[test]
    fn pairings_show_while_waiting_and_failed_ones_until_dismissed() {
        use gannet_api::v1::Pairing;
        let list = PairingList {
            pairings: vec![
                Pairing {
                    id: "in-a".into(),
                    incoming: true,
                    name: "Edit bay".into(),
                    code: "042917".into(),
                    state: PairingState::PairingWaiting as i32,
                    ..Default::default()
                },
                Pairing {
                    id: "out-1".into(),
                    address: "10.0.0.5:7700".into(),
                    state: PairingState::PairingFailed as i32,
                    detail: "connection refused".into(),
                    ..Default::default()
                },
                Pairing {
                    id: "out-2".into(),
                    name: "PC2".into(),
                    state: PairingState::PairingAccepted as i32,
                    ..Default::default()
                },
            ],
        };
        let cards = pairing_cards(&list, &BTreeSet::new());
        assert_eq!(
            cards.len(),
            2,
            "an accepted pairing shows as Trusted instead"
        );
        assert_eq!(cards[0].code, "042 917");
        assert!(cards[0].waiting);
        assert_eq!(cards[1].who, "10.0.0.5:7700");
        assert_eq!(cards[1].failed.as_deref(), Some("connection refused"));
        let dismissed = BTreeSet::from(["out-1".to_owned()]);
        assert_eq!(pairing_cards(&list, &dismissed).len(), 1);
        assert_eq!(sentence_case("connection refused"), "Connection refused.");
    }

    #[test]
    fn the_lan_address_is_shown_first() {
        let all: Vec<String> = [
            "127.0.0.1:7711",
            "[fe80::1]:7711",
            "192.0.2.35:7711",
            "[::1]:7711",
        ]
        .map(String::from)
        .to_vec();
        assert_eq!(shown_address(&all), "192.0.2.35:7711 (+3)");
        assert_eq!(shown_address(&["pc2:7700".to_owned()]), "pc2:7700");
        assert_eq!(shown_address(&[]), "");
    }

    #[test]
    fn the_card_names_this_pc() {
        let info = AgentInfo {
            hostname: "PC1".into(),
            device_name: "Scanner room".into(),
            device_words: "Able Cherry".into(),
            fingerprint: format!("0013{}", "7f3a".repeat(15)),
            ..Default::default()
        };
        assert_eq!(
            this_pc_card(&info),
            Some((
                "Scanner room".to_owned(),
                "Able Cherry \u{b7} 7f3a \u{b7} PC1".to_owned()
            ))
        );
        assert_eq!(this_pc_card(&AgentInfo::default()), None);
    }
}
