//! The Settings sheet: what new transfers start with, the accent color, the
//! speed graph, what the background agent does by itself, updates, where this
//! PC listens (advanced), who may use the agent, and how the
//! agent runs. This PC's name, exports and received files live in Devices &
//! Exports.
//!
//! Transfer defaults, the accent, the graph and updates apply at once and are
//! kept on this PC; what the background agent does applies at once too.
//! The rest is the agent's settings file: the sheet reads it each time it
//! opens and sends all of it with Save (what it does not show, as read).
//! The agent checks it; a refused value shows its message under its own
//! field and nothing typed is lost. A change that applies only after the
//! agent restarts says so, with how to restart this agent.

use gannet_api::SettingField;
use gannet_api::v1::{AgentInfo, UpdateSettingsResponse};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, IconName, Placement, Sizable as _, StyledExt as _,
    WindowExt as _,
    alert::Alert,
    button::{Button, ButtonVariants as _},
    form::{field, v_form},
    h_flex,
    input::{Input, InputEvent, InputState},
    radio::{Radio, RadioGroup},
    spinner::Spinner,
    v_flex,
};
use gpui_kit::{
    AnyElement, App, AppContext as _, Context, Entity, InteractiveElement as _, IntoElement,
    ParentElement as _, Render, SharedString, Styled as _, Subscription, TestSupportExt as _,
    Window, div, prelude::FluentBuilder as _, px,
};

use crate::agent_link::AgentLink;
use crate::palette::Accent;
use crate::prefs;
use crate::settings_model::{SaveError, SettingsValues, restart_note, sentence, service_facts};
use crate::updates::Updates;

/// Why nothing came back from the link.
const LINK_ENDED: &str = "the connection to the agent has ended";

/// The input of one allowed account.
struct UserInput {
    input: Entity<InputState>,
    _subscription: Subscription,
}

/// The sheet's state; lives as long as the window.
pub struct SettingsPanel {
    link: AgentLink,
    updates: Entity<Updates>,
    listen: Entity<InputState>,
    listen_empty: bool,
    /// The listen address field is shown (it is folded to a summary).
    network_open: bool,
    /// The settings as read, for what the sheet does not show.
    kept: SettingsValues,
    users: Vec<UserInput>,
    loading: bool,
    load_error: Option<String>,
    saving: bool,
    error: Option<SaveError>,
    saved: Option<UpdateSettingsResponse>,
    /// The values as last read or saved, to tell unsaved changes.
    clean: Option<SettingsValues>,
    info: Option<AgentInfo>,
    /// Whether the agent keeps this PC awake while it copies; `None` from
    /// one that can't be told here.
    keep_awake: Option<bool>,
    /// A change to it, or Quit, waits for the agent.
    asking_agent: bool,
    /// Why the last of these, or starting at logon, didn't work.
    agent_error: Option<String>,
    /// Why an entry couldn't be put into Explorer's menu, or taken out.
    #[cfg(windows)]
    menu_error: Option<String>,
    /// Why the shortcut that pastes couldn't be turned on, off or changed.
    #[cfg(windows)]
    paste_error: Option<String>,
    /// While new keys for it are chosen: takes every key press.
    #[cfg(windows)]
    choosing_keys: Option<Subscription>,
    /// Bumped on every load, so a late answer to an earlier one is ignored.
    generation: u64,
    _listen: Subscription,
    _updates: Subscription,
}

impl std::fmt::Debug for SettingsPanel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SettingsPanel")
            .field("loading", &self.loading)
            .field("saving", &self.saving)
            .field("error", &self.error)
            .finish_non_exhaustive()
    }
}

impl SettingsPanel {
    /// An empty panel; [`open`] fills it from the agent.
    pub fn new(
        link: AgentLink,
        updates: Entity<Updates>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Self {
        let (listen, sub) = make_input("Not listening: this PC only receives", "", window, cx);
        let watch_updates = cx.observe(&updates, |_, _, cx| cx.notify());
        Self {
            link,
            updates,
            listen,
            listen_empty: true,
            network_open: false,
            kept: SettingsValues::default(),
            users: Vec::new(),
            loading: false,
            load_error: None,
            saving: false,
            error: None,
            saved: None,
            clean: None,
            info: None,
            keep_awake: None,
            asking_agent: false,
            agent_error: None,
            #[cfg(windows)]
            menu_error: None,
            #[cfg(windows)]
            paste_error: None,
            #[cfg(windows)]
            choosing_keys: None,
            generation: 0,
            _listen: sub,
            _updates: watch_updates,
        }
    }

    /// What the sheet holds now.
    pub fn values(&self, cx: &App) -> SettingsValues {
        let text = |i: &Entity<InputState>| i.read(cx).value().to_string();
        SettingsValues {
            listen: text(&self.listen),
            allowed_users: self.users.iter().map(|u| text(&u.input)).collect(),
            ..self.kept.clone()
        }
    }

    /// Whether the settings are still being read.
    pub fn is_loading(&self) -> bool {
        self.loading
    }

    /// Whether a save waits for the agent.
    pub fn is_saving(&self) -> bool {
        self.saving
    }

    /// Whether a switch of the background agent, or Quit, waits for it.
    pub fn is_asking_agent(&self) -> bool {
        self.asking_agent
    }

    /// Why the last save was refused, if it was.
    pub fn error(&self) -> Option<&SaveError> {
        self.error.as_ref()
    }

    /// The agent's answer to the last save, if it took.
    pub fn saved(&self) -> Option<&UpdateSettingsResponse> {
        self.saved.as_ref()
    }

    /// Whether what is shown differs from what the agent has.
    pub fn has_unsaved_changes(&self, cx: &App) -> bool {
        self.clean.as_ref().is_some_and(|c| *c != self.values(cx))
    }

    /// What to do for the last save to take effect, when it needs a restart.
    pub fn restart_note(&self) -> Option<String> {
        restart_note(self.saved.as_ref()?, self.info.as_ref())
    }

    /// Read the settings from the agent again (what was typed is replaced).
    pub fn load(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        self.generation += 1;
        let generation = self.generation;
        self.loading = true;
        self.load_error = None;
        self.error = None;
        self.saved = None;
        self.agent_error = None;
        #[cfg(windows)]
        {
            self.choosing_keys = None;
            self.paste_error = None;
            self.menu_error = None;
        }
        self.info = self.link.snapshot().info;
        cx.notify();
        let answer = self.link.settings();
        cx.spawn_in(window, async move |this, cx| {
            let result = answer.await.unwrap_or_else(|_| Err(LINK_ENDED.into()));
            let _ = this.update_in(cx, |this, window, cx| {
                if this.generation != generation {
                    return;
                }
                this.loading = false;
                match result {
                    Ok(s) => {
                        let values = SettingsValues::from_api(&s);
                        this.set_values(&values, window, cx);
                        this.keep_awake = s.keep_awake;
                        this.clean = Some(this.values(cx));
                    }
                    Err(e) => this.load_error = Some(format!("Couldn't read the settings: {e}")),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Show the listen address field unfolded (Network settings…).
    pub fn open_network(&mut self, cx: &mut Context<'_, Self>) {
        self.network_open = true;
        cx.notify();
    }

    fn set_values(&mut self, v: &SettingsValues, window: &mut Window, cx: &mut Context<'_, Self>) {
        self.kept = v.clone();
        self.listen
            .update(cx, |i, cx| i.set_value(v.listen.clone(), window, cx));
        self.listen_empty = v.listen.trim().is_empty();
        self.users = v
            .allowed_users
            .iter()
            .map(|u| user_input(u, window, cx))
            .collect();
    }

    /// Check and save everything shown. The agent's answer shows in the
    /// sheet; the sheet stays open.
    pub fn save(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        if self.saving || self.loading || self.load_error.is_some() {
            return;
        }
        self.error = None;
        self.saved = None;
        self.saving = true;
        cx.notify();
        let sent = self.values(cx);
        let answer = self.link.update_settings(sent.request());
        cx.spawn_in(window, async move |this, cx| {
            let result = answer
                .await
                .unwrap_or_else(|_| Err(SaveError::general(LINK_ENDED)));
            let _ = this.update(cx, |this, cx| {
                this.saving = false;
                // The restart note depends on how the agent runs.
                this.info = this.link.snapshot().info.or(this.info.take());
                match result {
                    Ok(saved) => {
                        this.saved = Some(saved);
                        this.clean = Some(sent);
                    }
                    Err(e) => this.error = Some(e),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// A field was typed in: its error and the last save's note no longer
    /// describe what is shown.
    fn edited(&mut self, input: &Entity<InputState>, cx: &mut Context<'_, Self>) {
        let field = if input == &self.listen {
            self.listen_empty = input.read(cx).value().trim().is_empty();
            Some(SettingField::Listen)
        } else {
            self.users
                .iter()
                .position(|u| &u.input == input)
                .map(SettingField::AllowedUser)
        };
        if field.is_some() && self.error.as_ref().is_some_and(|e| e.field == field) {
            self.error = None;
        }
        self.saved = None;
        cx.notify();
    }

    /// Rows moved: errors that name a row by position no longer fit.
    fn rows_changed(&mut self, cx: &mut Context<'_, Self>) {
        if self
            .error
            .as_ref()
            .is_some_and(|e| matches!(e.field, Some(SettingField::AllowedUser(_))))
        {
            self.error = None;
        }
        self.saved = None;
        cx.notify();
    }

    fn add_user(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        let row = user_input("", window, cx);
        row.input.update(cx, |i, cx| i.focus(window, cx));
        self.users.push(row);
        self.rows_changed(cx);
    }

    fn remove_user(&mut self, ix: usize, cx: &mut Context<'_, Self>) {
        if ix < self.users.len() {
            self.users.remove(ix);
            self.rows_changed(cx);
        }
    }

    /// The agent's message for `field`, if the last save was refused there.
    fn field_error(&self, field: SettingField) -> Option<SharedString> {
        self.error
            .as_ref()
            .filter(|e| e.field == Some(field))
            .map(|e| sentence(&e.message).into())
    }

    fn error_line(&self, id: String, text: SharedString, cx: &Context<'_, Self>) -> AnyElement {
        crate::ui::field_error(id, text, cx)
    }

    /// Where other PCs reach this one: a summary, and the address field
    /// behind Change….
    fn render_network(&self, cx: &Context<'_, Self>) -> AnyElement {
        let listen = self.listen.read(cx).value().to_string();
        let running_on = self
            .info
            .as_ref()
            .map(|i| i.listen.clone())
            .filter(|l| !l.is_empty());
        let open = self.network_open || self.field_error(SettingField::Listen).is_some();
        let summary = match (self.listen_empty, &running_on) {
            (true, Some(at)) => format!("{} (from the agent's command line)", listen_summary(at)),
            _ => listen_summary(&listen),
        };
        let listen_help = match (self.listen_empty, running_on) {
            // The agent listens though the file says not to: the command line.
            (true, Some(at)) => format!(
                "The settings file has none, but this run listens on {at}, given on the \
                 agent's command line."
            ),
            (true, None) => "Not listening: other PCs can't copy from this one or receive what \
                             it sends. Enter an address such as 0.0.0.0:7700."
                .to_owned(),
            (false, _) => "Address and port other PCs reach this one at while it is visible. \
                           0.0.0.0 means every network; 127.0.0.1 only this PC. A change \
                           applies at once."
                .to_owned(),
        };
        v_flex()
            .gap_2()
            .child(section_title(
                "Network (advanced)",
                "Rarely changed: where this PC listens for other PCs.",
                cx,
            ))
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        div()
                            .id("settings-listen-summary")
                            .test_support()
                            .flex_1()
                            .min_w_0()
                            .text_sm()
                            .child(summary),
                    )
                    .when(!open, |this| {
                        this.child(
                            Button::new("settings-network-change")
                                .small()
                                .outline()
                                .label("Change…")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.network_open = true;
                                    this.listen.update(cx, |i, cx| i.focus(window, cx));
                                    cx.notify();
                                })),
                        )
                    }),
            )
            .when(open, |this| {
                this.child(
                    v_form().small().child(
                        field()
                            .label("Listen address")
                            .description(listen_help)
                            .when_some(self.field_error(SettingField::Listen), |this, e| {
                                this.error(e)
                            })
                            .child(Input::new(&self.listen).id("settings-listen").small()),
                    ),
                )
            })
            .into_any_element()
    }

    fn render_users(&self, cx: &Context<'_, Self>) -> AnyElement {
        let help = if cfg!(windows) {
            "Accounts that may use this agent besides the account it runs as and \
             administrators, as NAME or DOMAIN\\NAME. Takes effect when the agent restarts."
        } else {
            "A group whose members may use this agent, as group:NAME. Takes effect when the \
             agent restarts."
        };
        let rows = self.users.iter().enumerate().map(|(i, row)| {
            v_flex()
                .gap_1()
                .child(
                    h_flex()
                        .gap_2()
                        .child(
                            div().flex_1().min_w_0().child(
                                Input::new(&row.input)
                                    .id(SharedString::from(format!("settings-user-{i}")))
                                    .small(),
                            ),
                        )
                        .child(
                            Button::new(SharedString::from(format!("settings-user-remove-{i}")))
                                .small()
                                .ghost()
                                .icon(IconName::Close)
                                .tooltip("Remove this account")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.remove_user(i, cx);
                                })),
                        ),
                )
                .when_some(self.field_error(SettingField::AllowedUser(i)), |this, e| {
                    this.child(self.error_line(format!("settings-user-error-{i}"), e, cx))
                })
        });
        v_flex()
            .gap_2()
            .child(section_title("Who may use the agent", help, cx))
            .children(rows)
            .child(
                h_flex().child(
                    Button::new("settings-add-user")
                        .small()
                        .ghost()
                        .icon(IconName::Plus)
                        .label(if cfg!(windows) {
                            "Add account"
                        } else {
                            "Add group"
                        })
                        .on_click(cx.listener(|this, _, window, cx| this.add_user(window, cx))),
                ),
            )
            .into_any_element()
    }

    fn render_agent(&self, cx: &Context<'_, Self>) -> AnyElement {
        let theme = cx.theme();
        let body: AnyElement = match &self.info {
            Some(info) => v_flex()
                .gap_1()
                .children(service_facts(info).into_iter().map(|(label, value)| {
                    h_flex()
                        .gap_2()
                        .items_start()
                        .text_sm()
                        .child(
                            div()
                                .w(px(110.))
                                .flex_none()
                                .text_color(theme.muted_foreground)
                                .child(label),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .child(crate::model::breakable_path(&value)),
                        )
                }))
                .into_any_element(),
            None => div()
                .text_sm()
                .text_color(theme.muted_foreground)
                .child("The agent has not said yet.")
                .into_any_element(),
        };
        v_flex()
            .gap_2()
            .child(section_title(
                "About this agent",
                "How the agent on this PC runs. Change these with gannet-agent service.",
                cx,
            ))
            .child(body)
            .into_any_element()
    }
}

impl Render for SettingsPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        if self.loading {
            return h_flex()
                .gap_2()
                .text_sm()
                .text_color(cx.theme().muted_foreground)
                .child(Spinner::new().small())
                .child("Reading the agent's settings…")
                .into_any_element();
        }
        if let Some(e) = &self.load_error {
            return Alert::error("settings-load-error", e.clone())
                .small()
                .into_any_element();
        }
        // A refusal about a value this sheet does not show (it is changed
        // in Devices & Exports) shows here.
        let general_error = self
            .error
            .as_ref()
            .filter(|e| {
                !matches!(
                    e.field,
                    Some(SettingField::Listen | SettingField::AllowedUser(_))
                )
            })
            .map(|e| format!("Couldn't save: {}", sentence(&e.message)));
        let restart = self.restart_note();
        let applied = self
            .saved
            .as_ref()
            .filter(|s| !s.restart_needed)
            .map(|s| format!("Saved. {}", sentence(&s.message)).trim().to_owned());
        v_flex()
            .gap_5()
            // Applies at once, and is what people come here for most.
            .child(render_defaults(cx))
            .child(render_accent(cx))
            .child(render_graph(cx))
            .children(self.render_menu(cx))
            .children(self.render_paste(cx))
            .child(self.render_background(cx))
            .child(
                v_flex()
                    .gap_2()
                    .child(section_title(
                        "Updates",
                        "New versions of gannet are published on github.com.",
                        cx,
                    ))
                    .child(self.updates.update(cx, |u, cx| u.render_settings(cx))),
            )
            .child(self.render_network(cx))
            .child(self.render_users(cx))
            .child(self.render_agent(cx))
            .when_some(general_error, |this, e| {
                this.child(observed(
                    "settings-save-error",
                    Alert::error("save-error", e).small(),
                ))
            })
            .when_some(applied, |this, text| {
                this.child(observed(
                    "settings-saved",
                    Alert::success("saved", text).small(),
                ))
            })
            .when_some(restart, |this, text| {
                this.child(observed(
                    "settings-restart",
                    Alert::warning("restart", text)
                        .small()
                        .title("Saved. Restart the agent to apply it"),
                ))
            })
            .into_any_element()
    }
}

/// What new transfers start with (also set with Save as default on a
/// card). Applies at once and is kept on this PC; Save does not touch it.
fn render_defaults(cx: &Context<'_, SettingsPanel>) -> AnyElement {
    let d = prefs::current(cx).defaults.unwrap_or_default();
    let policy = gannet_api::copy::parse_conflict(&d.on_conflict).ok();
    let selected = crate::copy_form::POLICIES
        .iter()
        .position(|(p, _)| Some(*p) == policy);
    let check = |key: &'static str,
                 text: &'static str,
                 on: bool,
                 set: fn(&mut crate::copy_form::Defaults, bool)| {
        gpui_kit::component::checkbox::Checkbox::new(SharedString::from(format!(
            "settings-default-{key}"
        )))
        .label(text)
        .tooltip(crate::copy_form::option_help(key))
        .checked(on)
        .on_click(move |checked: &bool, _, cx| {
            let on = *checked;
            prefs::update(cx, |p| {
                set(p.defaults.get_or_insert_with(Default::default), on)
            });
        })
    };
    v_flex()
        .gap_2()
        .child(section_title(
            "New transfers",
            "What a new transfer starts with; each can still change it. Save as default on \
             one sets these too.",
            cx,
        ))
        .child(div().text_xs().child("If files exist"))
        .child(
            RadioGroup::horizontal("settings-default-policy")
                .children(crate::copy_form::POLICIES.into_iter().map(|(p, t)| {
                    Radio::new(SharedString::from(format!(
                        "settings-default-policy-{}",
                        p.name()
                    )))
                    .label(t)
                }))
                .selected_index(selected)
                .on_click(|ix, _, cx| {
                    let p = crate::copy_form::POLICIES[*ix].0;
                    prefs::update(cx, |prefs| {
                        prefs
                            .defaults
                            .get_or_insert_with(Default::default)
                            .on_conflict = p.name().to_owned();
                    });
                }),
        )
        .child(
            h_flex()
                .flex_wrap()
                .gap_x_4()
                .gap_y_1()
                .child(check("verify", "Read back", d.verify, |d, on| {
                    d.verify = on
                }))
                .child(check(
                    "hash",
                    "Compare by contents",
                    d.compare_hash,
                    |d, on| d.compare_hash = on,
                ))
                .child(check(
                    "created",
                    "Keep created time",
                    d.keep_created,
                    |d, on| d.keep_created = on,
                ))
                .child(check(
                    "attributes",
                    "Keep attributes",
                    d.keep_attributes,
                    |d, on| d.keep_attributes = on,
                ))
                .child(check(
                    "resume",
                    "Auto-resume",
                    !d.no_auto_resume,
                    |d, on| d.no_auto_resume = !on,
                ))
                .child(check(
                    "checksums",
                    "Save checksums when done",
                    d.save_checksums,
                    |d, on| d.save_checksums = on,
                )),
        )
        .child(
            h_flex().child(
                Button::new("settings-default-reset")
                    .small()
                    .ghost()
                    .label("Reset to gannet's defaults")
                    .on_click(|_, _, cx| prefs::update(cx, |p| p.defaults = None)),
            ),
        )
        .into_any_element()
}

/// The accent color. Applies at once and is kept on this PC, like the
/// defaults above it.
fn render_accent(cx: &Context<'_, SettingsPanel>) -> AnyElement {
    let now = prefs::current(cx).accent;
    v_flex()
        .gap_2()
        .child(section_title(
            "Accent color",
            "For what is selected or checked, the main buttons and progress. Green, amber \
             and red keep their meaning.",
            cx,
        ))
        .child(
            h_flex()
                .flex_wrap()
                .gap_x_4()
                .gap_y_1()
                .children(Accent::ALL.map(|accent| {
                    h_flex()
                        .gap_1p5()
                        .child(
                            Radio::new(SharedString::from(format!(
                                "settings-accent-{}",
                                accent.name()
                            )))
                            .label(accent.label())
                            .checked(accent == now)
                            .on_click(move |_, window, cx| {
                                prefs::update(cx, |p| p.accent = accent);
                                crate::palette::apply(window, cx);
                            }),
                        )
                        .child(div().size_3().flex_none().bg(accent.swatch()))
                })),
        )
        .into_any_element()
}

/// Whether the speed graph glides. Applies at once and is kept on this PC.
fn render_graph(cx: &Context<'_, SettingsPanel>) -> AnyElement {
    v_flex()
        .gap_2()
        .child(section_title(
            "Speed graph",
            "Turn Smooth off on a slow PC: the graph then moves in steps and takes less \
             processing power.",
            cx,
        ))
        .child(
            gpui_kit::component::checkbox::Checkbox::new("settings-smooth-graph")
                .label("Smooth")
                .checked(!prefs::current(cx).no_smooth_graph)
                .on_click(|on: &bool, _, cx| prefs::update(cx, |p| p.no_smooth_graph = !on)),
        )
        .into_any_element()
}

impl SettingsPanel {
    /// What the agent does by itself, and its end. Applies at once.
    fn render_background(&self, cx: &Context<'_, Self>) -> AnyElement {
        use gpui_kit::component::checkbox::Checkbox;
        // Windows starts and stops a service.
        let service = self.info.as_ref().map(|i| i.service.as_str());
        let service = service.filter(|s| !s.is_empty());
        #[cfg(windows)]
        let at_logon = service.is_none().then(|| {
            Checkbox::new("settings-agent-logon")
                .label("Start when I log in to Windows")
                .checked(crate::autostart::at_logon())
                .on_click(cx.listener(|this, on: &bool, _, cx| {
                    let done = crate::autostart::set_at_logon(*on);
                    this.agent_error = done.err().map(|e| format!("Couldn't change this: {e}"));
                    cx.notify();
                }))
        });
        #[cfg(not(windows))]
        let at_logon = None::<Checkbox>;
        let awake = self.keep_awake.map(|on| {
            Checkbox::new("settings-keep-awake")
                .label("Keep this PC awake while files are copied")
                .checked(on)
                .disabled(self.asking_agent)
                .on_click(cx.listener(|this, on: &bool, _, cx| this.set_keep_awake(*on, cx)))
        });
        let dim = cx.theme().muted_foreground;
        let note = |text: String| div().text_xs().text_color(dim).child(text);
        let end = match service {
            Some(name) => note(format!(
                "It runs as the Windows service {name}, which Windows starts and stops."
            ))
            .into_any_element(),
            None => h_flex()
                .gap_2()
                .child(
                    Button::new("settings-quit")
                        .small()
                        .outline()
                        .label("Quit gannet")
                        .loading(self.asking_agent)
                        .disabled(self.asking_agent)
                        .on_click(cx.listener(|this, _, window, cx| this.quit(window, cx))),
                )
                .child(note(quit_note(shortcut_on())).flex_1().min_w_0())
                .into_any_element(),
        };
        v_flex()
            .gap_2()
            .child(section_title(
                "Background agent",
                "It does the copying and answers other PCs, also while this window is closed.",
                cx,
            ))
            .children(at_logon)
            .children(awake)
            .child(end)
            .when_some(self.agent_error.clone(), |this, e| {
                this.child(self.error_line("settings-agent-error".into(), e.into(), cx))
            })
            .into_any_element()
    }

    fn set_keep_awake(&mut self, on: bool, cx: &mut Context<'_, Self>) {
        self.asking_agent = true;
        self.agent_error = None;
        cx.notify();
        let saving = self.link.change_settings(move |s| s.keep_awake = Some(on));
        cx.spawn(async move |this, cx| {
            let result = saving.await;
            let _ = this.update(cx, |this, cx| {
                this.asking_agent = false;
                match result {
                    Ok(saved) => this.keep_awake = saved.settings.and_then(|s| s.keep_awake),
                    Err(e) => this.agent_error = Some(format!("Couldn't change this: {e}")),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Stop the agent and close the window; asks first if that interrupts
    /// something.
    fn quit(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        let Some(loses) = crate::agent_update::quitting_interrupts(&self.link.snapshot()) else {
            self.quit_now(cx);
            return;
        };
        let this = cx.weak_entity();
        window.open_alert_dialog(cx, move |alert, _, _| {
            let this = this.clone();
            alert
                .title("Quit gannet now?")
                .description(loses)
                .ok_text("Quit")
                .cancel_text("Keep running")
                .show_cancel(true)
                .on_ok(move |_, _, cx| {
                    let _ = this.update(cx, |this, cx| this.quit_now(cx));
                    true
                })
        });
    }

    fn quit_now(&mut self, cx: &mut Context<'_, Self>) {
        self.asking_agent = true;
        self.agent_error = None;
        cx.notify();
        let answer = self.link.quit_agent();
        cx.spawn(async move |this, cx| {
            let result = answer.await.unwrap_or_else(|_| Err(LINK_ENDED.into()));
            let _ = this.update(cx, |this, cx| {
                this.asking_agent = false;
                match result {
                    Ok(()) => cx.quit(),
                    Err(e) => this.agent_error = Some(format!("Couldn't stop the agent: {e}")),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// gannet's entries in Explorer's context menu. Apply at once.
    #[cfg(windows)]
    fn render_menu(&self, cx: &Context<'_, Self>) -> Option<AnyElement> {
        use crate::explorer_menu::{COPY, PASTE};
        let entries = [
            ("copy", COPY, "for files and folders"),
            ("paste", PASTE, "for folders, drives and the space in them"),
        ];
        let entries = entries.map(|(id, entry, place)| {
            gpui_kit::component::checkbox::Checkbox::new(SharedString::from(format!(
                "settings-menu-{id}"
            )))
            .label(format!("{} ({place})", entry.text))
            .checked(entry.is_on())
            .on_click(cx.listener(move |this, on: &bool, _, cx| {
                let done = crate::explorer_menu::set(&entry, *on);
                this.menu_error = done.err().map(|e| format!("Couldn't change the menu: {e}"));
                cx.notify();
            }))
        });
        Some(
            v_flex()
                .gap_2()
                .child(section_title(
                    "Right-click menu",
                    "What gannet adds to the menu of Explorer and of other file managers that \
                     show the same entries. Windows 11 has them under Show more options.",
                    cx,
                ))
                .children(entries)
                .when_some(self.menu_error.clone(), |this, e| {
                    this.child(self.error_line("settings-menu-error".into(), e.into(), cx))
                })
                .into_any_element(),
        )
    }

    /// Only on Windows so far.
    #[cfg(not(windows))]
    fn render_menu(&self, _: &Context<'_, Self>) -> Option<AnyElement> {
        None
    }

    /// The shortcut that pastes with gannet. Applies at once.
    #[cfg(windows)]
    fn render_paste(&self, cx: &Context<'_, Self>) -> Option<AnyElement> {
        let keys = prefs::current(cx).paste_keys.unwrap_or_default();
        let usual = crate::shortcut::Shortcut::default();
        let help = format!(
            "Copy files with Ctrl+C as usual, then press {keys} in Explorer or Arke: gannet \
             copies them into the open folder. Ctrl+V stays as it is."
        );
        // Four keys held make a long label.
        let row = h_flex().flex_wrap().gap_x_3().gap_y_1().items_center();
        let row = if self.choosing_keys.is_some() {
            row.child(
                div()
                    .text_sm()
                    .child("Press the new keys. Esc keeps the ones before."),
            )
            .child(
                Button::new("settings-paste-cancel")
                    .small()
                    .outline()
                    .label("Cancel")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.choosing_keys = None;
                        this.paste_error = None;
                        cx.notify();
                    })),
            )
        } else {
            let to_usual = usual.clone();
            row.child(
                gpui_kit::component::checkbox::Checkbox::new("settings-paste-key")
                    .label(format!("{keys} pastes with gannet"))
                    .checked(crate::paste::key_on())
                    .on_click(cx.listener(move |this, on: &bool, _, cx| {
                        this.paste_error = crate::paste::set_key(*on, &keys).err();
                        cx.notify();
                    })),
            )
            .child(
                Button::new("settings-paste-change")
                    .small()
                    .outline()
                    .label("Change keys…")
                    .on_click(cx.listener(|this, _, _, cx| this.choose_keys(cx))),
            )
            .when(prefs::current(cx).paste_keys.is_some(), |row| {
                row.child(
                    Button::new("settings-paste-usual")
                        .small()
                        .ghost()
                        .label(format!("Back to {usual}"))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.paste_error = crate::paste::change_keys(&to_usual, cx).err();
                            cx.notify();
                        })),
                )
            })
        };
        Some(
            v_flex()
                .gap_2()
                .child(section_title("Paste with gannet", &help, cx))
                .child(row)
                .when(
                    self.choosing_keys.is_some() && self.paste_error.is_none(),
                    |this| {
                        // Windows gives a press of such keys only to that program.
                        this.child(
                            div()
                                .text_xs()
                                .text_color(cx.theme().muted_foreground)
                                .child("If nothing happens, another program has taken these keys."),
                        )
                    },
                )
                .when_some(self.paste_error.clone(), |this, e| {
                    this.child(self.error_line("settings-paste-error".into(), e.into(), cx))
                })
                .into_any_element(),
        )
    }

    /// Take the next keys pressed in the window as the shortcut, before
    /// anything else gets them.
    #[cfg(windows)]
    fn choose_keys(&mut self, cx: &mut Context<'_, Self>) {
        self.paste_error = None;
        let this = cx.weak_entity();
        self.choosing_keys = Some(cx.intercept_keystrokes(move |event, window, cx| {
            let keys = event.keystroke.clone();
            let shown = window.has_active_sheet(cx);
            let _ = this.update(cx, |this, cx| {
                if this.choosing_keys.is_none() {
                    return;
                }
                if !shown {
                    // Settings was closed meanwhile.
                    this.choosing_keys = None;
                    return;
                }
                cx.stop_propagation();
                if keys.key == "escape" {
                    this.choosing_keys = None;
                    this.paste_error = None;
                } else if let Some(pressed) = crate::shortcut::Shortcut::pressed(&keys) {
                    let changed = pressed.and_then(|k| crate::paste::change_keys(&k, cx));
                    // After a refusal, others can be pressed right away.
                    if changed.is_ok() {
                        this.choosing_keys = None;
                    }
                    this.paste_error = changed.err();
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    /// Only on Windows so far.
    #[cfg(not(windows))]
    fn render_paste(&self, _: &Context<'_, Self>) -> Option<AnyElement> {
        None
    }
}

/// Whether the shortcut that pastes waits for its keys, without a window.
fn shortcut_on() -> bool {
    #[cfg(windows)]
    return crate::paste::key_on();
    #[cfg(not(windows))]
    false
}

/// What Quit does, beside its button.
fn quit_note(shortcut: bool) -> String {
    let mut text = "Stops the agent and closes this window. Copies that aren't done go on when \
                    gannet starts again."
        .to_owned();
    if shortcut {
        text += " The shortcut that pastes stays on and starts the agent when you use it.";
    }
    text
}

/// Open the Settings sheet with the listen address unfolded.
pub fn open_network(panel: &Entity<SettingsPanel>, window: &mut Window, cx: &mut App) {
    open(panel, window, cx);
    panel.update(cx, |p, cx| p.open_network(cx));
}

/// "Port 7700 · all networks": where `listen` lets other PCs in.
pub fn listen_summary(listen: &str) -> String {
    let listen = listen.trim();
    if listen.is_empty() {
        return "Not listening".to_owned();
    }
    let (host, port) = match listen.rsplit_once(':') {
        Some((h, p)) if !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()) => (h, p),
        _ => return listen.to_owned(),
    };
    let host = host.trim_start_matches('[').trim_end_matches(']');
    let reach = match host {
        "0.0.0.0" | "::" | "" => "all networks".to_owned(),
        "127.0.0.1" | "::1" | "localhost" => "this PC only".to_owned(),
        other => format!("only on {other}"),
    };
    format!("Port {port} \u{b7} {reach}")
}

/// `child` under element ID `id`, which UI tests can find.
fn observed(id: &'static str, child: impl IntoElement) -> AnyElement {
    div().id(id).test_support().child(child).into_any_element()
}

/// A text input reporting its edits to the panel; Enter saves.
fn make_input(
    placeholder: &str,
    text: &str,
    window: &mut Window,
    cx: &mut Context<'_, SettingsPanel>,
) -> (Entity<InputState>, Subscription) {
    let placeholder = placeholder.to_owned();
    let input = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder));
    if !text.is_empty() {
        input.update(cx, |i, cx| i.set_value(text.to_owned(), window, cx));
    }
    let sub = cx.subscribe_in(
        &input,
        window,
        |this: &mut SettingsPanel, input, event: &InputEvent, window, cx| match event {
            InputEvent::Change => this.edited(input, cx),
            InputEvent::PressEnter { .. } => this.save(window, cx),
            _ => {}
        },
    );
    (input, sub)
}

fn user_input(text: &str, window: &mut Window, cx: &mut Context<'_, SettingsPanel>) -> UserInput {
    let placeholder = if cfg!(windows) {
        "DOMAIN\\name"
    } else {
        "group:name"
    };
    let (input, sub) = make_input(placeholder, text, window, cx);
    UserInput {
        input,
        _subscription: sub,
    }
}

fn section_title(title: &str, help: &str, cx: &Context<'_, SettingsPanel>) -> AnyElement {
    v_flex()
        .gap_0p5()
        .child(div().text_sm().font_semibold().child(title.to_owned()))
        .child(
            div()
                .text_xs()
                .text_color(cx.theme().muted_foreground)
                .child(help.to_owned()),
        )
        .into_any_element()
}

/// The sheet's pinned footer: Close and Save, following the panel.
pub struct SettingsActions {
    panel: Entity<SettingsPanel>,
    _observe: Subscription,
}

impl std::fmt::Debug for SettingsActions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SettingsActions").finish_non_exhaustive()
    }
}

impl SettingsActions {
    fn new(panel: Entity<SettingsPanel>, cx: &mut Context<'_, Self>) -> Self {
        let observe = cx.observe(&panel, |_, _, cx| cx.notify());
        Self {
            panel,
            _observe: observe,
        }
    }
}

impl Render for SettingsActions {
    fn render(&mut self, _: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        let p = self.panel.read(cx);
        let (saving, blocked) = (p.is_saving(), p.is_loading() || p.load_error.is_some());
        // Where the save stands, next to Save rather than at the end of the
        // sheet.
        let status = if p.has_unsaved_changes(cx) {
            Some(("Unsaved changes", cx.theme().muted_foreground))
        } else if p.saved().is_some_and(|s| s.restart_needed) {
            Some(("Saved · restart the agent to apply", cx.theme().warning))
        } else if p.saved().is_some() {
            Some(("Saved", cx.theme().success))
        } else {
            None
        };
        let panel = self.panel.clone();
        h_flex()
            .w_full()
            .justify_end()
            .gap_2()
            .child(
                div()
                    .id("settings-status")
                    .test_support()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_sm()
                    .when_some(status, |this, (text, color)| {
                        this.text_color(color).child(text)
                    }),
            )
            .child(
                Button::new("settings-close")
                    .small()
                    .label("Close")
                    .on_click(|_, window, cx| window.close_sheet(cx)),
            )
            .child(
                Button::new("settings-save")
                    .small()
                    .primary()
                    .label("Save")
                    .loading(saving)
                    .disabled(saving || blocked)
                    .on_click(move |_, window, cx| {
                        panel.update(cx, |p, cx| p.save(window, cx));
                    }),
            )
    }
}

/// Open the Settings sheet for `panel` (kept by the caller) and read the
/// agent's settings into it.
pub fn open(panel: &Entity<SettingsPanel>, window: &mut Window, cx: &mut App) {
    panel.update(cx, |p, cx| {
        p.network_open = false;
        p.load(window, cx);
    });
    let actions = cx.new(|cx| SettingsActions::new(panel.clone(), cx));
    let content = panel.clone();
    window.open_sheet_at(Placement::Right, cx, move |sheet, _, _| {
        sheet
            .title("Settings")
            .size(gpui_kit::rems(crate::SHEET_WIDTH))
            .child(content.clone())
            .footer(actions.clone())
    });
}

#[cfg(test)]
mod tests {
    use super::listen_summary;

    #[test]
    fn the_listen_address_is_summed_up_for_people() {
        assert_eq!(
            listen_summary("0.0.0.0:7700"),
            "Port 7700 \u{b7} all networks"
        );
        assert_eq!(listen_summary("[::]:7700"), "Port 7700 \u{b7} all networks");
        assert_eq!(
            listen_summary("127.0.0.1:7742"),
            "Port 7742 \u{b7} this PC only"
        );
        assert_eq!(
            listen_summary("192.168.0.5:7700"),
            "Port 7700 \u{b7} only on 192.168.0.5"
        );
        assert_eq!(listen_summary(" "), "Not listening");
    }
}
