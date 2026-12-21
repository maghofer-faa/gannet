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
use std::path::PathBuf;

use gannet_api::v1::{
    AgentInfo, Device, DeviceList, DropList, DropState, IncomingOffer, OfferState, PairingList,
    PairingState, SendDropRequest, SentDrop, TrustedList,
};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, IconName, Sizable as _, StyledExt as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    input::{Input, InputEvent, InputState},
    menu::{DropdownMenu as _, PopupMenuItem},
    switch::Switch,
    tag::Tag,
    v_flex,
};
use gpui_kit::{
    AnyElement, AppContext as _, Context, Entity, ExternalPaths, InteractiveElement as _,
    IntoElement, ParentElement as _, PathPromptOptions, Render, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, TestSupportExt as _, Window, div,
    prelude::FluentBuilder as _,
};

use crate::agent_link::{AgentLink, DropCommand, TrustCommand};
use crate::model::human_bytes;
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
    /// Open Settings (Manage exports…).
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
    /// Its two words and short code, OS: "Wise Cherry · 7f3a · Windows".
    pub detail: String,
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
    let os = match d.os.as_str() {
        "windows" => "Windows",
        "linux" => "Linux",
        "macos" => "macOS",
        _ => "",
    };
    if !os.is_empty() {
        detail.push(os.to_owned());
    }
    if !d.discovered {
        detail.push("not seen on the network".to_owned());
    }
    DeviceRow {
        key: if d.fingerprint.is_empty() {
            format!("addr-{}", d.addresses.first().cloned().unwrap_or_default())
        } else {
            d.fingerprint.clone()
        },
        name: d.name.clone(),
        detail: detail.join(" \u{b7} "),
        addresses: shown_address(&d.addresses),
        found: d.discovered,
        added: d.added,
        trusted: d.trusted,
        // The address added is the one an added-only device lists; a found
        // device that was also added lists it among its own.
        added_address: d.added.then(|| d.addresses.first().cloned()).flatten(),
        fingerprint: d.fingerprint.clone(),
        send_to: best_address(&d.addresses),
        can_pair: !d.trusted && !d.fingerprint.is_empty() && d.protocol_version >= PAIR_VERSION,
        asks: false,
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
    detail.push("not on the network now".to_owned());
    DeviceRow {
        key: d.fingerprint.clone(),
        name: if d.name.is_empty() {
            d.words.clone()
        } else {
            d.name.clone()
        },
        detail: detail.join(" \u{b7} "),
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
    adding: bool,
    add_error: Option<String>,
    /// The agent's settings, for where received transfers go (loaded when
    /// the tab shows), and a change to them being saved.
    settings: Option<gannet_api::v1::AgentSettings>,
    saving_receive: bool,
    receive_error: Option<String>,
    _address: Subscription,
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
        Self {
            link,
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
            adding: false,
            add_error: None,
            settings: None,
            saving_receive: false,
            receive_error: None,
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

    /// Save a change to where received transfers go.
    fn save_receive(
        &mut self,
        change: impl FnOnce(&mut gannet_api::v1::AgentSettings),
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let Some(mut settings) = self.settings.clone() else {
            return;
        };
        change(&mut settings);
        self.saving_receive = true;
        self.receive_error = None;
        cx.notify();
        let answer = self.link.update_settings(settings.clone());
        cx.spawn_in(window, async move |this, cx| {
            let result = answer.await;
            let _ = this.update(cx, |this, cx| {
                this.saving_receive = false;
                match result {
                    Ok(Ok(_)) => this.settings = Some(settings),
                    Ok(Err(e)) => this.receive_error = Some(e.message),
                    Err(_) => this.receive_error = Some("the agent did not answer".into()),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Ask for the folder received transfers go to.
    fn browse_receive(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        let answer = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Receive here".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            if let Ok(Ok(Some(paths))) = answer.await
                && let Some(dir) = paths.into_iter().next()
            {
                let _ = this.update_in(cx, |this, window, cx| {
                    let dir = dir.to_string_lossy().into_owned();
                    this.save_receive(move |s| s.receive_folder = dir, window, cx);
                });
            }
        })
        .detach();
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
            cx.notify();
        }
    }

    /// The pairings shown.
    /// How many things wait for an answer here: offers, and requests to
    /// pair from other PCs. The Remote tab shows the count.
    pub fn waiting_count(&self) -> usize {
        self.offers().len()
            + self
                .pairings()
                .iter()
                .filter(|p| p.incoming && p.waiting)
                .count()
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
            let answer = self.link.drop_command(DropCommand::Send(SendDropRequest {
                path: path.display().to_string(),
                address: address.clone(),
                fingerprint: row.fingerprint.clone(),
            }));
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

    /// Ask for files or a folder, then send them to the PC of `row`.
    fn pick_and_send(
        &mut self,
        row: DeviceRow,
        folder: bool,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let answer = cx.prompt_for_paths(PathPromptOptions {
            files: !folder,
            directories: folder,
            multiple: true,
            prompt: Some(format!("Send to {}", row.name).into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            if let Ok(Ok(Some(paths))) = answer.await
                && !paths.is_empty()
            {
                let _ = this.update_in(cx, |this, window, cx| {
                    this.send_paths(&row, paths, window, cx);
                });
            }
        })
        .detach();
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
        let answer = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Put it here".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            if let Ok(Ok(Some(paths))) = answer.await
                && let Some(dir) = paths.into_iter().next()
            {
                let _ = this.update_in(cx, |this, window, cx| {
                    this.drop_command(
                        format!("offer-{id}"),
                        DropCommand::Accept(id, dir.display().to_string()),
                        format!("accept what {from} sends"),
                        window,
                        cx,
                    );
                });
            }
        })
        .detach();
    }

    /// Whether this PC listens (is visible) now.
    pub fn is_visible(&self) -> bool {
        self.info.as_ref().is_some_and(|i| !i.listen.is_empty())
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
        let help = if visible && (listen.starts_with("127.") || listen.starts_with("[::1]")) {
            format!(
                "Only programs on this PC can reach it (listening on {listen}); set a network \
                 address in Settings for other PCs."
            )
        } else if visible {
            format!("Other PCs find this one and can copy from its exports. Listening on {listen}.")
        } else {
            "Other PCs cannot find this one or copy from it. It can still copy from them."
                .to_owned()
        };
        v_flex()
            .id("this-pc")
            .gap_3()
            .p_4()
            .rounded_lg()
            .border_1()
            .border_color(theme.border)
            .child(
                v_flex()
                    .gap_0p5()
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child("This PC on the network"),
                    )
                    .child(div().text_lg().font_semibold().child(name))
                    .when(!under.is_empty(), |this| {
                        this.child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(under),
                        )
                    }),
            )
            .child(
                Switch::new("visible-switch")
                    .label("Visible on the network")
                    .checked(visible)
                    .disabled(self.switching)
                    .on_click(cx.listener(|this, checked: &bool, window, cx| {
                        this.set_visible(*checked, window, cx);
                    })),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(help),
            )
            .when_some(self.switch_error.clone(), |this, e| {
                this.child(field_error(
                    "visible-error",
                    format!("Couldn't change this: {e}."),
                    cx,
                ))
            })
            .when_some(self.receive(), |this, (folder, ask)| {
                let folder = if folder.trim().is_empty() {
                    "Downloads\\gannet".to_owned()
                } else {
                    folder
                };
                this.child(
                    v_flex()
                        .id("receive-settings")
                        .test_support()
                        .gap_2()
                        .pt_2()
                        .border_t_1()
                        .border_color(theme.border)
                        .child(
                            h_flex()
                                .gap_2()
                                .child(
                                    v_flex()
                                        .flex_1()
                                        .min_w_0()
                                        .child(div().text_sm().child("Received transfers go to"))
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(theme.muted_foreground)
                                                .truncate()
                                                .child(format!("{folder}, in a folder per device")),
                                        ),
                                )
                                .child(
                                    Button::new("receive-browse")
                                        .small()
                                        .outline()
                                        .label("Change…")
                                        .disabled(self.saving_receive)
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.browse_receive(window, cx);
                                        })),
                                ),
                        )
                        .child(
                            Switch::new("receive-ask")
                                .label("Ask where, every time")
                                .checked(ask)
                                .disabled(self.saving_receive)
                                .on_click(cx.listener(|this, checked: &bool, window, cx| {
                                    let on = *checked;
                                    this.save_receive(
                                        move |s| s.ask_receive_folder = on,
                                        window,
                                        cx,
                                    );
                                })),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(if ask {
                                    "You pick the folder when you accept a transfer."
                                } else {
                                    "Transfers from devices you always accept from land here."
                                }),
                        )
                        .when_some(self.receive_error.clone(), |this, e| {
                            this.child(field_error(
                                "receive-error",
                                format!("Couldn't change this: {e}."),
                                cx,
                            ))
                        }),
                )
            })
            .into_any_element()
    }

    fn render_devices(&self, cx: &Context<'_, Self>) -> AnyElement {
        let theme = cx.theme();
        let (trusted, nearby): (Vec<DeviceRow>, Vec<DeviceRow>) =
            self.rows().into_iter().partition(|r| r.trusted);
        let visible = self.is_visible();
        let view = cx.entity().downgrade();
        let discovery_error = self
            .devices
            .as_ref()
            .map(|d| d.discovery_error.clone())
            .filter(|e| !e.is_empty());
        let empty = if self.devices.is_none() {
            "This agent does not look for other PCs yet; update gannet-agent."
        } else {
            "No other PCs found. PCs on this subnet appear here while they are visible; add \
             others by address."
        };
        v_flex()
            .gap_2()
            .flex_1()
            .min_w_0()
            .when_some(discovery_error, |this, e| {
                this.child(
                    div()
                        .text_xs()
                        .text_color(theme.warning)
                        .child(format!("Not looking on the network: {e}")),
                )
            })
            .when(!trusted.is_empty(), |this| {
                this.child(section_title(
                    "Trusted devices",
                    "Paired with this one: they see the exports for trusted devices, and you \
                     choose for each whether to accept what it sends without asking.",
                    cx,
                ))
                .children(
                    trusted
                        .into_iter()
                        .map(|r| self.render_row(r, visible, &view, cx)),
                )
            })
            .child(div().pt_2().child(section_title(
                "Nearby devices",
                "Send a file or folder with Send…, or drop it onto a PC.",
                cx,
            )))
            .when(nearby.is_empty(), |this| {
                this.child(
                    div()
                        .py_2()
                        .text_sm()
                        .text_color(theme.muted_foreground)
                        .child(empty),
                )
            })
            .children(
                nearby
                    .into_iter()
                    .map(|r| self.render_row(r, visible, &view, cx)),
            )
            .child(
                v_flex()
                    .gap_1()
                    .pt_2()
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child("A PC on another subnet or over a VPN: add it by address."),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .child(Input::new(&self.address).id("add-address").small()),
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
                    }),
            )
            .into_any_element()
    }
}

impl RemoteView {
    /// One PC: its name and how it is reached, Send…, Trust… and its menu.
    fn render_row(
        &self,
        r: DeviceRow,
        visible: bool,
        view: &gpui_kit::WeakEntity<Self>,
        cx: &Context<'_, Self>,
    ) -> gpui_kit::AnyElement {
        let theme = cx.theme();
        let remove = r.added_address.clone();
        let why_not = if !visible {
            Some("Make this PC visible to send: the other PC copies from it")
        } else {
            r.cannot_send
        };
        let dropped = r.clone();
        let send = {
            let view = view.clone();
            let row = r.clone();
            Button::new(SharedString::from(format!("send-{}", r.key)))
                .small()
                .outline()
                .label("Send…")
                .disabled(why_not.is_some())
                .when_some(why_not, |b, why| b.tooltip(why))
                .dropdown_menu(move |menu, _, _| {
                    let (file_view, folder_view) = (view.clone(), view.clone());
                    let (file_row, folder_row) = (row.clone(), row.clone());
                    menu.item(PopupMenuItem::new("Files…").on_click(move |_, window, cx| {
                        let row = file_row.clone();
                        let _ = file_view.update(cx, |v, cx| {
                            v.pick_and_send(row, false, window, cx);
                        });
                    }))
                    .item(
                        PopupMenuItem::new("Folder…").on_click(move |_, window, cx| {
                            let row = folder_row.clone();
                            let _ = folder_view.update(cx, |v, cx| {
                                v.pick_and_send(row, true, window, cx);
                            });
                        }),
                    )
                })
        };
        h_flex()
            .id(SharedString::from(format!("device-{}", r.key)))
            .when(why_not.is_none(), |row| {
                row.drag_over::<ExternalPaths>(|style, _, _, cx| {
                    style.border_color(cx.theme().primary).bg(cx.theme().accent)
                })
                .on_drop(cx.listener(
                    move |this, paths: &ExternalPaths, window, cx| {
                        this.send_paths(&dropped, paths.paths().to_vec(), window, cx);
                    },
                ))
            })
            .gap_3()
            .px_3()
            .py_2()
            .rounded_md()
            .border_1()
            .border_color(theme.border)
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_0p5()
                    .child(
                        h_flex()
                            .gap_2()
                            .child(
                                div()
                                    .text_sm()
                                    .font_semibold()
                                    .truncate()
                                    .child(r.name.clone()),
                            )
                            .when(r.trusted, |this| {
                                this.child(Tag::success().small().child("Trusted"))
                            })
                            .when(r.added, |this| {
                                this.child(Tag::secondary().small().child("Added"))
                            }),
                    )
                    .when(!r.detail.is_empty(), |this| {
                        this.child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .truncate()
                                .child(r.detail.clone()),
                        )
                    }),
            )
            .child(
                div()
                    .flex_none()
                    .max_w_64()
                    .truncate()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(r.addresses.clone()),
            )
            .child(send)
            .when(r.can_pair, |this| {
                let row = r.clone();
                let busy = self.busy.contains(&format!("pair-{}", r.key))
                    || self
                        .pairings()
                        .iter()
                        .any(|p| p.waiting && !p.incoming && p.fingerprint == r.fingerprint);
                this.child(
                    Button::new(SharedString::from(format!("trust-{}", r.key)))
                        .small()
                        .outline()
                        .label("Trust…")
                        .disabled(busy)
                        .tooltip("Pair with this PC: both show a code to check")
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.pair(&row, window, cx);
                        })),
                )
            })
            .when(r.trusted, |this| this.child(self.accept_control(&r, cx)))
            .child(self.row_menu(&r, cx))
            .when_some(remove, |this, address| {
                this.child(
                    Button::new(SharedString::from(format!("remove-device-{}", r.key)))
                        .xsmall()
                        .ghost()
                        .icon(IconName::Close)
                        .tooltip("Forget this device")
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.remove_device(address.clone(), window, cx);
                        })),
                )
            })
            .into_any_element()
    }
}

impl RemoteView {
    /// What this PC shares, and the way to change it.
    fn render_exports(&self, cx: &Context<'_, Self>) -> impl IntoElement {
        use gannet_api::v1::ExportAudience;
        let theme = cx.theme();
        let exports = self
            .info
            .as_ref()
            .map(|i| i.exports.clone())
            .unwrap_or_default();
        let audience = |a: i32| match ExportAudience::try_from(a) {
            Ok(ExportAudience::ExportTrusted) => "Trusted PCs",
            Ok(ExportAudience::ExportDevices) => "Chosen PCs",
            _ => "Everyone",
        };
        v_flex()
            .id("this-pc-exports")
            .gap_2()
            .p_4()
            .rounded_lg()
            .border_1()
            .border_color(theme.border)
            .child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(format!("Exports ({})", exports.len())),
            )
            .when(exports.is_empty(), |this| {
                this.child(
                    div()
                        .text_sm()
                        .text_color(theme.muted_foreground)
                        .child("No folders shared."),
                )
            })
            .children(exports.into_iter().map(|e| {
                h_flex()
                    .gap_2()
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .child(div().text_sm().font_semibold().truncate().child(e.name))
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .truncate()
                                    .child(e.path),
                            ),
                    )
                    .child(Tag::secondary().small().child(audience(e.audience)))
            }))
            .child(
                Button::new("manage-exports")
                    .small()
                    .outline()
                    .label("Manage exports…")
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(RemoteEvent::OpenSettings))),
            )
    }
}

/// A section's title and the line under it.
fn section_title(
    title: &'static str,
    help: &'static str,
    cx: &Context<'_, RemoteView>,
) -> impl IntoElement {
    v_flex()
        .gap_0p5()
        .child(div().text_sm().font_semibold().child(title))
        .child(
            div()
                .text_xs()
                .text_color(cx.theme().muted_foreground)
                .child(help),
        )
}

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
            .ghost()
            .label(if asks {
                "Accept from it: ask"
            } else {
                "Accept from it: always"
            })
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

    fn row_menu(&self, r: &DeviceRow, cx: &Context<'_, Self>) -> AnyElement {
        let view = cx.entity().downgrade();
        let row = r.clone();
        Button::new(SharedString::from(format!("more-{}", r.key)))
            .small()
            .ghost()
            .icon(IconName::Ellipsis)
            .tooltip("More")
            .dropdown_menu(move |menu, _, _| {
                let (copy_view, untrust_view) = (view.clone(), view.clone());
                let address = row.send_to.clone();
                let menu = menu.item(
                    PopupMenuItem::new("Copy from…")
                        .disabled(address.is_none())
                        .on_click(move |_, _, cx| {
                            if let Some(a) = address.clone() {
                                let _ = copy_view.update(cx, |_, cx| {
                                    cx.emit(RemoteEvent::CopyFrom(a));
                                });
                            }
                        }),
                );
                if !row.trusted {
                    return menu;
                }
                let (fp2, name2) = (row.fingerprint.clone(), row.name.clone());
                menu.separator()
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
                        .p_3()
                        .rounded_md()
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
                                        .child(div().text_sm().font_semibold().child(title))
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

    /// What other PCs send here and wait for an answer on.
    fn render_offers(&self, cx: &Context<'_, Self>) -> Option<AnyElement> {
        let cards = self.offers();
        if cards.is_empty() {
            return None;
        }
        let theme = cx.theme();
        Some(
            v_flex()
                .gap_2()
                .child(div().text_sm().font_semibold().child("Sent to this PC"))
                .children(cards.into_iter().map(|c| {
                    let busy = self.busy.contains(&format!("offer-{}", c.id));
                    let where_to = if c.dest.is_empty() {
                        "Accept asks where to put it.".to_owned()
                    } else {
                        format!("Accept puts it in {}", c.dest)
                    };
                    let (accept, other, decline) = (c.clone(), c.clone(), c.clone());
                    v_flex()
                        .id(SharedString::from(format!("offer-{}", c.id)))
                        .gap_2()
                        .p_3()
                        .rounded_md()
                        .border_1()
                        .border_color(theme.primary)
                        .child(
                            v_flex()
                                .gap_0p5()
                                .child(
                                    h_flex()
                                        .gap_2()
                                        .child(
                                            div()
                                                .text_sm()
                                                .font_semibold()
                                                .child(format!("{} sends you", c.from)),
                                        )
                                        .when(c.trusted, |this| {
                                            this.child(Tag::success().small().child("Trusted"))
                                        }),
                                )
                                .child(div().text_sm().child(c.what.clone()))
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .truncate()
                                        .child(where_to),
                                ),
                        )
                        .when(!c.error.is_empty(), |this| {
                            this.child(field_error(
                                SharedString::from(format!("offer-error-{}", c.id)),
                                format!("The last try failed: {}. Accept to try again.", c.error),
                                cx,
                            ))
                        })
                        .child(
                            h_flex()
                                .gap_2()
                                .child(
                                    Button::new(SharedString::from(format!("accept-{}", c.id)))
                                        .small()
                                        .primary()
                                        .label("Accept")
                                        .loading(busy)
                                        .disabled(busy)
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.accept(&accept, false, window, cx);
                                        })),
                                )
                                .when(!c.dest.is_empty(), |this| {
                                    this.child(
                                        Button::new(SharedString::from(format!(
                                            "accept-to-{}",
                                            c.id
                                        )))
                                        .small()
                                        .outline()
                                        .label("Accept to…")
                                        .disabled(busy)
                                        .on_click(
                                            cx.listener(move |this, _, window, cx| {
                                                this.accept(&other, true, window, cx);
                                            }),
                                        ),
                                    )
                                })
                                .child(
                                    Button::new(SharedString::from(format!("decline-{}", c.id)))
                                        .small()
                                        .ghost()
                                        .label("Decline")
                                        .disabled(busy)
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.drop_command(
                                                format!("offer-{}", decline.id),
                                                DropCommand::Decline(decline.id),
                                                format!("decline what {} sends", decline.from),
                                                window,
                                                cx,
                                            );
                                        })),
                                ),
                        )
                }))
                .into_any_element(),
        )
    }

    /// What this PC sent and how it went.
    fn render_sent(&self, cx: &Context<'_, Self>) -> Option<AnyElement> {
        let rows = self.sent();
        if rows.is_empty() {
            return None;
        }
        let theme = cx.theme();
        Some(
            v_flex()
                .gap_2()
                .child(div().text_sm().font_semibold().child("Sent from this PC"))
                .children(rows.into_iter().map(|r| {
                    let busy = self.busy.contains(&format!("unsend-{}", r.token));
                    let token = r.token.clone();
                    let what = r.what.clone();
                    h_flex()
                        .id(SharedString::from(format!("sent-{}", r.token)))
                        .gap_3()
                        .px_3()
                        .py_2()
                        .rounded_md()
                        .border_1()
                        .border_color(theme.border)
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .gap_0p5()
                                .child(
                                    div()
                                        .text_sm()
                                        .truncate()
                                        .child(format!("{} to {}", r.what, r.to)),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(if r.bad {
                                            theme.danger
                                        } else {
                                            theme.muted_foreground
                                        })
                                        .truncate()
                                        .child(r.state.clone()),
                                ),
                        )
                        .when(r.live, |this| {
                            this.child(
                                Button::new(SharedString::from(format!("unsend-{}", r.token)))
                                    .small()
                                    .ghost()
                                    .label("Take back")
                                    .disabled(busy)
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.drop_command(
                                            format!("unsend-{token}"),
                                            DropCommand::Cancel(token.clone()),
                                            format!("take back {what}"),
                                            window,
                                            cx,
                                        );
                                    })),
                            )
                        })
                }))
                .into_any_element(),
        )
    }
}

impl Render for RemoteView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        let pairings = self.render_pairings(cx);
        let offers = self.render_offers(cx);
        let sent = self.render_sent(cx);
        h_flex()
            .id("remote")
            .size_full()
            .items_start()
            .gap_6()
            .p_4()
            .overflow_y_scroll()
            .child(
                v_flex()
                    .w_80()
                    .flex_none()
                    .gap_4()
                    .child(self.render_this_pc(cx))
                    .child(self.render_exports(cx)),
            )
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_6()
                    .when_some(self.notice.clone(), |this, n| {
                        this.child(field_error("remote-notice", n, cx))
                    })
                    .children(pairings)
                    .children(offers)
                    .child(self.render_devices(cx))
                    .children(sent),
            )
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
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let rows = device_rows(&list);
        assert_eq!(rows[0].detail, "Able Cherry \u{b7} 7f3a \u{b7} Windows");
        assert!(rows[0].found && !rows[0].added);
        assert_eq!(rows[0].added_address, None);
        assert_eq!(rows[1].detail, "not seen on the network");
        assert_eq!(rows[1].added_address.as_deref(), Some("pc2:7700"));
        assert_eq!(rows[1].key, "addr-pc2:7700");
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
        assert!(r.detail.ends_with("not on the network now"), "{}", r.detail);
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
