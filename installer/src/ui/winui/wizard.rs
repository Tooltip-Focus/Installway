// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Gaëtan Dezeiraud, Louis Pinaud
//! The full installer wizard: License, Choose, Progress, Done/Error, with
//! plugin-contributed pages spliced in before the install.
//!
//! One render function of one [`Model`]. Sizes are DIPs, so the Win32 wizard's
//! 96-dpi numbers carry over unchanged and XAML handles per-monitor scaling.

use super::banner::StagedBanner;
#[cfg(debug_assertions)]
use super::model::Progress;
use super::model::{
    Dialog, Model, PERM_ERROR, Phase, QUERIED_STEP, Signal, WIZARD, has_plugin_pages,
};
use super::plugin_page;
use super::worker::{self, Feed};
use crate::ui::license_markdown::{self, BUILT_IN_LICENSE, Block, BlockKind};
use crate::ui::wizard_engine::Step;
use crate::ui::{config, payload, tr};
use common::model::launch_option::LaunchOption;
use common::model::payload_kind::PayloadKind;
use std::path::{Path, PathBuf};
use std::time::Duration;
use windows_reactor::*;
use winui_support::widgets::card;

pub(super) const WIN_W: f64 = 700.0;
pub(super) const WIN_H: f64 = 540.0;
const BANNER_H: f64 = 72.0;
const PAD: f64 = 24.0;

#[derive(Clone)]
pub(super) struct SetState<T>(Callback<T>);
impl<T> SetState<T> {
    pub(super) fn call(&self, value: T) {
        _ = self.0.call(value);
    }
}

pub(super) enum Message {
    Set(Model),
    Poll,
    /// The app's light/dark theme, at start and whenever Windows switches it.
    Scheme(ColorScheme),
}

pub(super) struct WizardApp {
    model: Model,
    feed: Feed,
    attached: bool,
    scheme: ColorScheme,
    banner: Option<StagedBanner>,
    banner_dark: Option<StagedBanner>,
}

impl WizardApp {
    fn poll(context: &ComponentContext<Self>) {
        _ = context.spawn_background(|_| {
            std::thread::sleep(Duration::from_millis(50));
            Message::Poll
        });
    }

    /// The banner for the theme and the ink for text drawn over it. The main
    /// banner is authored light, so its ink stays dark whatever the theme; the
    /// optional dark banner replaces it in dark mode, with light ink.
    fn banner_art(&self) -> Option<(String, Color)> {
        match &self.banner_dark {
            Some(dark) if self.scheme == ColorScheme::Dark => {
                Some((dark.uri(), Color::rgb(0xF3, 0xF3, 0xF3)))
            }
            _ => (self.banner.as_ref()).map(|b| (b.uri(), Color::rgb(0x33, 0x33, 0x33))),
        }
    }
}

/// A unit handler that clones the model, mutates it, and commits.
fn on(
    model: &Model,
    set: &SetState<Model>,
    f: impl Fn(&mut Model) + 'static,
) -> impl Fn() + 'static {
    let model = model.clone();
    let set = set.clone();
    move || {
        let mut next = model.clone();
        f(&mut next);
        set.call(next);
    }
}

impl Component for WizardApp {
    type Input = ();
    type Message = Message;
    fn create(_: &(), context: &ComponentContext<Self>) -> Self {
        let feed = Feed {
            signal: Default::default(),
            progress: Default::default(),
        };
        let mut model = Model::new(&config().default_path);
        start_flow(&mut model, &feed);
        super::attach_window(feed.signal.clone());
        Self::poll(context);
        let stage = |png: &Option<Vec<u8>>, name| StagedBanner::write(png.as_deref()?, name);
        Self {
            banner: stage(&config().loaded.banner_png, "banner"),
            banner_dark: stage(&config().loaded.banner_dark_png, "banner-dark"),
            model,
            feed,
            attached: false,
            scheme: ColorScheme::Light,
        }
    }
    fn update(&mut self, message: Message, context: &ComponentContext<Self>) {
        match message {
            Message::Set(m) => self.model = m,
            Message::Scheme(scheme) => self.scheme = scheme,
            Message::Poll => {
                if !self.attached && super::active_hwnd() != 0 {
                    super::attach_window(self.feed.signal.clone());
                    super::MAIN_HWND.center_once();
                    self.attached = true;
                }
                self.model.progress = self.feed.progress.get();
                let signal = self.feed.signal.take();
                if signal != Signal::None {
                    _ = apply_signal(&mut self.model, &signal, &self.feed);
                }
                Self::poll(context);
            }
        }
    }
    fn view(&self, _: &(), cx: &mut ViewContext<Self>) -> View {
        cx.window_title(payload().product.clone());
        cx.window_visuals(
            WindowVisuals::new()
                .backdrop(WindowBackdrop::Mica)
                .client_size(WIN_W, WIN_H),
        );
        let on_scheme = cx.callback(Message::Scheme);
        cx.on_color_scheme(on_scheme);
        let model = self.model.clone();
        let set = SetState(cx.callback(Message::Set));
        Grid::new()
            .rows([
                GridLength::Auto,
                GridLength::Auto,
                GridLength::STAR,
                GridLength::Auto,
            ])
            .children((
                TitleBar::new().title(payload().product.clone()).grid_row(0),
                Border::new()
                    .grid_row(1)
                    .content(banner(&model, self.banner_art())),
                Border::new()
                    .grid_row(2)
                    .margin(Thickness::new(PAD, 12.0, PAD, 12.0))
                    .content(content(&model, &set)),
                Border::new()
                    .grid_row(3)
                    .content(buttons(&model, &set, &self.feed)),
                dialog(&model, &set),
            ))
    }
}

// ---- Header --------------------------------------------------------------

/// A packaged banner image with the title overlaid, or a large title on Mica.
fn banner(model: &Model, art: Option<(String, Color)>) -> View {
    let (header, sub) = banner_text(model);
    let header = TextBlock::new()
        .text(header)
        .font_weight(FontWeight::SEMI_BOLD);
    let sub = TextBlock::new().text(sub);

    match art {
        // Two children in one grid cell overlap in declaration order.
        Some((uri, ink)) => Grid::new().height(BANNER_H).children((
            Image::new()
                .source(uri)
                .unwrap()
                .stretch(Stretch::UniformToFill),
            StackPanel::new()
                .spacing(2.0)
                .vertical_alignment(VerticalAlignment::Center)
                .margin(Thickness::new(PAD, 0.0, PAD, 0.0))
                .children((
                    header.font_size(20.0).foreground(ink),
                    sub.font_size(12.0).foreground(ink),
                )),
        )),
        None => StackPanel::new()
            .spacing(4.0)
            .margin(Thickness::new(PAD, 12.0, PAD, 4.0))
            .children((
                header.font_size(28.0),
                sub.font_size(14.0).foreground(ThemeBrush::PrimaryText),
            )),
    }
}

/// Plugin pages borrow the header for their own title; every other phase shows
/// the product one, the Error page announcing the failure in its InfoBar.
fn banner_text(model: &Model) -> (String, String) {
    let t = tr();
    if model.phase == Phase::Plugin {
        let title = WIZARD.with(|w| w.borrow().as_ref().map(|z| z.current_title()));
        if let Some((title, sub)) = title
            && !title.is_empty()
        {
            return (title, sub);
        }
    }
    let p = payload();
    let header = t.fmt(
        "install.header",
        &[("product", &p.product), ("version", &p.to_version)],
    );
    let sub = match p.kind {
        PayloadKind::Full => t.get("install.sub_full"),
        PayloadKind::Patch => t.fmt(
            "install.sub_patch",
            &[
                ("from", p.from_version.as_deref().unwrap_or_default()),
                ("to", &p.to_version),
            ],
        ),
    };
    (header, sub)
}

// ---- Content -------------------------------------------------------------

fn content(model: &Model, set: &SetState<Model>) -> View {
    match model.phase {
        Phase::License => license_view(model, set),
        Phase::Choose => choose_view(model, set),
        Phase::Plugin => plugin_view(model, set),
        Phase::Progress | Phase::Done => progress_view(model, set),
        Phase::Error => error_view(model),
    }
}

/// A card as tall as its content, at the top of the page.
fn top_card(rows: StackPanel, children: impl IntoViews) -> View {
    Border::new()
        .vertical_alignment(VerticalAlignment::Top)
        .content(card(
            Border::new().padding(16.0).content(rows.children(children)),
        ))
}

/// A card filling the page, its content scrolling inside.
fn scroll_card(child: impl Into<View>) -> View {
    card(
        ScrollViewer::new()
            .vertical_scroll_bar_visibility(ScrollBarVisibility::Auto)
            .content(Border::new().padding(16.0).content(child)),
    )
}

/// A grid, not a stack: the EULA must absorb the leftover height, or the scroll
/// viewer sizes to its content and pushes the checkbox off-window.
fn license_view(model: &Model, set: &SetState<Model>) -> View {
    let text = payload()
        .license_for(tr().lang())
        .unwrap_or(BUILT_IN_LICENSE);
    let blocks = license_markdown::parse(text).blocks.into_iter();
    Grid::new()
        .rows([GridLength::STAR, GridLength::Auto])
        .children((
            Border::new().grid_row(0).content(scroll_card(
                StackPanel::new()
                    .spacing(8.0)
                    .children((View::keyed_fragment(blocks.map(markdown_block).enumerate()),)),
            )),
            CheckBox::new()
                .is_checked(model.license_accepted)
                .on_is_checked_changed(on_bool(model, set, |m, v| m.license_accepted = v))
                .margin(Thickness::new(4.0, 12.0, 0.0, 0.0))
                .grid_row(1)
                .content(tr().get("install.license_accept")),
        ))
}

/// Render one block of the shared Markdown model as a native rich-text control.
/// Keeping one control per block lets headings use their own size while the
/// surrounding StackPanel keeps paragraphs, lists and quotes in document order.
fn markdown_block(block: Block) -> RichTextBlock {
    let heading = block.heading_level();
    let mut inlines = Vec::new();
    let prefix = block.prefix();
    if !prefix.is_empty() {
        inlines.push(RichTextInline::Run(RichTextRun {
            text: prefix,
            is_bold: heading.is_some(),
            is_italic: block.quote_depth > 0,
        }));
    }
    for inline in block.inlines {
        for (index, part) in inline.text.split('\n').enumerate() {
            if index > 0 {
                inlines.push(RichTextInline::LineBreak);
            }
            if part.is_empty() {
                continue;
            }
            if let Some(uri) = &inline.link {
                inlines.push(RichTextInline::Hyperlink(RichTextHyperlink {
                    text: part.to_string(),
                    uri: uri.clone(),
                }));
            } else {
                inlines.push(RichTextInline::Run(RichTextRun {
                    text: part.to_string(),
                    is_bold: inline.bold || heading.is_some(),
                    // Reactor currently exposes bold/italic on rich runs. Code
                    // uses italic as the shared native fallback in both UIs.
                    is_italic: inline.italic || inline.code || block.quote_depth > 0,
                }));
            }
        }
    }
    let font_size = match heading {
        Some(1) => 24.0,
        Some(2) => 21.0,
        Some(3) => 18.0,
        Some(4) => 16.0,
        Some(5 | 6) => 14.0,
        _ if matches!(block.kind, BlockKind::Code) => 13.0,
        _ if matches!(block.kind, BlockKind::Rule) => 10.0,
        _ => 14.0,
    };
    let left = block.list_depth.saturating_sub(1) as f64 * 18.0;
    RichTextBlock::new()
        .paragraphs(RichText::single_paragraph(inlines))
        .font_size(font_size)
        .text_wrapping(TextWrapping::Wrap)
        .is_text_selection_enabled(true)
        .margin(Thickness::new(left, 0.0, 0.0, 0.0))
}

fn choose_view(model: &Model, set: &SetState<Model>) -> View {
    let picker = {
        let model = model.clone();
        let set = set.clone();
        move || {
            if let Some(picked) = super::pick_folder() {
                let mut next = model.clone();
                next.path = crate::ui::dest::with_product_subdir(&picked, &payload().product);
                set.call(next);
            }
        }
    };
    let warning = if blocks_install(&model.path) {
        InfoBar::new()
            .title(tr().get("install.path_not_empty"))
            .severity(InfoBarSeverity::Warning)
            .is_open(true)
            .is_closable(false)
            .into()
    } else {
        View::empty()
    };
    top_card(
        StackPanel::new().spacing(12.0),
        (
            tr().get("install.choose_label"),
            Grid::new()
                .columns([GridLength::STAR, GridLength::Auto])
                .children((
                    TextBox::new()
                        .text(model.path.clone())
                        .on_text_changed(on_string(model, set, |m, v| m.path = v))
                        .grid_column(0),
                    Button::new()
                        .on_click(picker)
                        .width(110.0)
                        .margin(Thickness::new(10.0, 0.0, 0.0, 0.0))
                        .grid_column(1)
                        .content(tr().get("install.browse")),
                )),
            warning,
        ),
    )
}

/// Scrollable, because a plugin can declare more widgets than the window is
/// tall; the Win32 backend can only clip them.
fn plugin_view(model: &Model, set: &SetState<Model>) -> View {
    let rows = WIZARD.with(|w| {
        w.borrow()
            .as_ref()
            .and_then(|z| {
                z.current()
                    .map(|f| plugin_page::render(&f.page, model, set))
            })
            .unwrap_or_default()
    });
    scroll_card(
        StackPanel::new()
            .spacing(plugin_page::ROW_GAP)
            .children((View::keyed_fragment(rows.into_iter().enumerate()),)),
    )
}

/// Progress and Done share the bar and status line; Done adds "run now".
fn progress_view(model: &Model, set: &SetState<Model>) -> View {
    let p = &model.progress;
    let done = model.phase == Phase::Done;
    let fraction = if p.total > 0 {
        (p.done as f64 / p.total as f64).clamp(0.0, 1.0) * 100.0
    } else if done {
        100.0
    } else {
        0.0
    };
    let (status, file) = if done {
        (tr().get("install.done"), String::new())
    } else if model.cancelling {
        (tr().get("install.cancelling"), String::new())
    } else if p.total > 0 {
        (
            format!("{}%", fraction as u32),
            crate::ui::display_path(&p.name),
        )
    } else {
        (p.name.clone(), String::new())
    };

    let run_now = if done && payload().launch_option != LaunchOption::Hidden {
        CheckBox::new()
            .is_checked(model.launch)
            .on_is_checked_changed(on_bool(model, set, |m, v| m.launch = v))
            .content(tr().get("install.run_now"))
    } else {
        View::empty()
    };
    top_card(
        StackPanel::new().spacing(16.0),
        (
            ProgressBar::new()
                .value(fraction)
                .minimum(0.0)
                .maximum(100.0)
                .horizontal_alignment(HorizontalAlignment::Stretch),
            StackPanel::new().spacing(4.0).height(48.0).children((
                TextBlock::new()
                    .text(status)
                    .foreground(ThemeBrush::PrimaryText),
                super::path_line(&file, |t| t.foreground(ThemeBrush::PrimaryText)),
            )),
            run_now,
        ),
    )
}

fn error_view(model: &Model) -> View {
    Grid::new()
        .rows([GridLength::Auto, GridLength::STAR])
        .children((
            InfoBar::new()
                .title(tr().get("install.err_title"))
                .message(tr().get("install.err_sub"))
                .severity(InfoBarSeverity::Error)
                .is_open(true)
                .is_closable(false)
                .margin(Thickness::new(0.0, 0.0, 0.0, 12.0))
                .grid_row(0),
            Border::new().grid_row(1).content(scroll_card(
                TextBlock::new()
                    .text(model.error_text.clone())
                    .text_wrapping(TextWrapping::Wrap)
                    .is_text_selection_enabled(true),
            )),
        ))
}

// ---- Button row ----------------------------------------------------------

fn buttons(model: &Model, set: &SetState<Model>, feed: &Feed) -> View {
    // An auto-run page drives itself, so it gets no nav at all.
    if model.phase == Phase::Plugin && model.auto_run {
        return Border::new().height(56.0).into();
    }

    let t = tr();
    let main = match model.phase {
        Phase::License => {
            // With nothing after it, Next is really the install trigger.
            let label = if config().skip_path && !has_plugin_pages() {
                "install.install"
            } else {
                "install.next"
            };
            primary(&t.get(label), model, set, feed, !model.busy)
        }
        Phase::Choose => {
            // With plugin pages pending, this advances instead of installing.
            let label = if has_plugin_pages() {
                "install.next"
            } else {
                "install.install"
            };
            let enabled = !model.busy && !blocks_install(&model.path);
            primary(&t.get(label), model, set, feed, enabled)
        }
        Phase::Plugin => primary(&t.get("install.next"), model, set, feed, !model.busy),
        Phase::Done | Phase::Error => {
            let finish = {
                let model = model.clone();
                move || {
                    if model.launch && model.phase == Phase::Done {
                        worker::launch_product(Path::new(&model.path));
                    }
                    super::close_window();
                }
            };
            Button::new()
                .style(ButtonStyle::Accent)
                .on_click(finish)
                .width(120.0)
                .content(t.get("install.finish"))
        }
        Phase::Progress => View::empty(),
    };

    let cancel = if matches!(model.phase, Phase::Done | Phase::Error) {
        View::empty()
    } else {
        let cancel = on(model, set, |m| {
            if m.phase == Phase::Progress {
                // Confirm first, so the worker can roll back cleanly.
                m.dialog = Some(Dialog::ConfirmCancel);
            } else {
                super::close_window();
            }
        });
        Button::new()
            .on_click(cancel)
            .width(120.0)
            .content(t.get("install.cancel"))
    };

    let back = if show_back(model) {
        Button::new()
            .on_click(back_handler(model, set))
            .is_enabled(!model.busy)
            .width(100.0)
            .horizontal_alignment(HorizontalAlignment::Left)
            .grid_column(0)
            .content(t.get("install.back"))
    } else {
        View::empty()
    };

    Grid::new()
        .columns([GridLength::Auto, GridLength::STAR])
        .margin(Thickness::new(PAD, 8.0, PAD, PAD))
        .children((
            back,
            StackPanel::new()
                .orientation(Orientation::Horizontal)
                .spacing(10.0)
                .horizontal_alignment(HorizontalAlignment::Right)
                .grid_column(1)
                .children((main, cancel)),
        ))
}

fn primary(label: &str, model: &Model, set: &SetState<Model>, feed: &Feed, enabled: bool) -> View {
    Button::new()
        .style(ButtonStyle::Accent)
        .is_enabled(enabled)
        .on_click(next_handler(model, set, feed))
        .width(110.0)
        .content(label)
}

fn show_back(model: &Model) -> bool {
    match model.phase {
        Phase::Choose => !config().skip_license,
        Phase::Plugin => {
            let has_builtin = !config().skip_path || !config().skip_license;
            WIZARD.with(|w| {
                w.borrow()
                    .as_ref()
                    .map(|z| z.wants_back() && (z.can_pop() || has_builtin))
                    .unwrap_or(false)
            })
        }
        _ => false,
    }
}

fn back_handler(model: &Model, set: &SetState<Model>) -> impl Fn() + 'static {
    on(model, set, |m| match m.phase {
        Phase::Choose => m.phase = Phase::License,
        Phase::Plugin => {
            let step = WIZARD.with(|w| w.borrow_mut().as_mut().map(|z| z.back()));
            match step {
                Some(Step::Show) => refresh_page(m),
                // Out of the first plugin page, back to the built-in flow.
                Some(Step::Exit) => {
                    m.phase = if !config().skip_path {
                        Phase::Choose
                    } else {
                        Phase::License
                    };
                }
                _ => {}
            }
        }
        _ => {}
    })
}

/// Validates the current phase, then advances or hands off to a worker.
fn next_handler(model: &Model, set: &SetState<Model>, feed: &Feed) -> impl Fn() + 'static {
    let model = model.clone();
    let set = set.clone();
    let feed = feed.clone();
    move || {
        let mut m = model.clone();
        match m.phase {
            Phase::License => {
                if !m.license_accepted {
                    m.dialog = Some(Dialog::Warn(tr().get("install.must_accept")));
                } else if !config().skip_path {
                    m.phase = Phase::Choose;
                } else if has_plugin_pages() {
                    begin_plugin_wizard(&mut m, &feed);
                } else {
                    commit_install(&mut m, &feed);
                }
            }
            Phase::Choose => {
                if !validate_path(&mut m) {
                    set.call(m);
                    return;
                }
                if has_plugin_pages() {
                    begin_plugin_wizard(&mut m, &feed);
                } else {
                    commit_install(&mut m, &feed);
                }
            }
            Phase::Plugin => {
                let page_missing = WIZARD.with(|w| {
                    w.borrow().as_ref().and_then(|z| {
                        z.current()
                            .and_then(|f| plugin_page::first_missing_required(&f.page, &m.answers))
                    })
                });
                if page_missing.is_some() {
                    m.dialog = Some(Dialog::Warn(plugin_page::required_warning()));
                    set.call(m);
                    return;
                }
                WIZARD.with(|w| {
                    if let Some(z) = w.borrow_mut().as_mut() {
                        z.commit(m.answers.clone());
                    }
                });
                step_forward(&mut m, &feed);
            }
            _ => {}
        }
        set.call(m);
    }
}

// ---- Flow control --------------------------------------------------------

/// Pick the first interactive page.
fn start_flow(m: &mut Model, feed: &Feed) {
    // `--preview` never runs a worker; everything below would try to install.
    #[cfg(debug_assertions)]
    if let Some(phase) = preview_phase() {
        apply_preview(m, phase, feed);
        return;
    }
    if config().skip_license && config().skip_path {
        if has_plugin_pages() {
            begin_plugin_wizard(m, feed);
        } else {
            commit_install(m, feed);
        }
    } else if config().skip_license {
        m.phase = Phase::Choose;
    } else {
        m.phase = Phase::License;
    }
}

fn begin_plugin_wizard(m: &mut Model, feed: &Feed) {
    m.phase = Phase::Plugin;
    step_forward(m, feed);
}

/// The canned preview wizard steps synchronously; a real one dispatches.
fn step_forward(m: &mut Model, feed: &Feed) {
    #[cfg(debug_assertions)]
    {
        let canned = WIZARD.with(|w| w.borrow().as_ref().map(|z| z.is_canned()).unwrap_or(false));
        if canned {
            let step = WIZARD.with(|w| w.borrow_mut().as_mut().map(|z| z.step_canned(|_| ())));
            if let Some(step) = step {
                act_step(m, step, feed);
            }
            return;
        }
    }
    let args = WIZARD.with(|w| w.borrow().as_ref().and_then(|z| z.step_args()));
    let Some(args) = args else {
        // Every plugin is exhausted, so install now.
        commit_install(m, feed);
        return;
    };
    if worker::dispatch_step(feed.clone(), args) {
        m.busy = true;
    }
}

fn act_step(m: &mut Model, step: Step, feed: &Feed) {
    match step {
        Step::Show => {
            m.phase = Phase::Plugin;
            m.auto_run = false;
            refresh_page(m);
        }
        Step::Install => commit_install(m, feed),
        Step::Stay => {}
        Step::Exit => {
            m.phase = if !config().skip_path {
                Phase::Choose
            } else if !config().skip_license {
                Phase::License
            } else {
                m.phase
            };
        }
        Step::AutoRun { marquee } => {
            m.phase = Phase::Plugin;
            m.auto_run = true;
            m.auto_marquee = marquee;
            m.plugin_progress = 0;
            refresh_page(m);
            let args = WIZARD.with(|w| w.borrow().as_ref().and_then(|z| z.step_args()));
            match args {
                Some(args) => {
                    if worker::dispatch_run(feed.clone(), args, marquee) {
                        m.busy = true;
                    }
                }
                None => commit_install(m, feed),
            }
        }
    }
}

/// Load the current plugin page's answers into the model.
fn refresh_page(m: &mut Model) {
    m.answers = WIZARD
        .with(|w| w.borrow().as_ref().map(|z| z.page_answers()))
        .unwrap_or_default();
}

fn commit_install(m: &mut Model, feed: &Feed) {
    if !validate_path(m) {
        return;
    }
    m.phase = Phase::Progress;
    m.busy = false;
    // From here the X must not silently kill a half-applied install.
    super::set_install_running(true);
    let inputs = WIZARD.with(|w| w.borrow().as_ref().map(|z| z.inputs()).unwrap_or_default());
    worker::start_install(feed.clone(), PathBuf::from(m.path.trim()), inputs);
}

fn validate_path(m: &mut Model) -> bool {
    if m.path.trim().is_empty() {
        m.dialog = Some(Dialog::Warn(tr().get("install.err_no_path")));
        return false;
    }
    if blocks_install(&m.path) {
        m.dialog = Some(Dialog::Warn(tr().get("install.path_not_empty")));
        return false;
    }
    true
}

// ---- Background signals --------------------------------------------------

/// `false` when nothing changed, so the caller can skip the state write.
fn apply_signal(m: &mut Model, signal: &Signal, feed: &Feed) -> bool {
    match signal {
        Signal::None => return false,
        Signal::CloseRequested => {
            m.dialog = Some(Dialog::ConfirmCancel);
        }
        Signal::Done => {
            m.phase = Phase::Done;
            m.busy = false;
            super::set_install_running(false);
            // Checked means on when the launch flag is set or an exe is known.
            m.launch = payload().launch_option == LaunchOption::Checked
                && (config().launch
                    || (payload().manifest.exe.as_ref()).is_some_and(|s| !s.is_empty()));
        }
        Signal::Error(text) => {
            m.error_text = text.clone();
            m.phase = Phase::Error;
            m.busy = false;
            super::set_install_running(false);
        }
        Signal::PermError => {
            // The UAC prompt is the user's yes/no, so retry elevated at once.
            let payload = PERM_ERROR.lock().ok().and_then(|mut p| p.take());
            if let Some(payload) = payload {
                worker::start_elevated_install(feed.clone(), payload);
            }
            return false;
        }
        Signal::PermDenied(path) => {
            m.busy = false;
            super::set_install_running(false);
            if !config().skip_path {
                m.phase = Phase::Choose;
                m.dialog = Some(Dialog::Warn(tr().get("install.perm_denied_path")));
            } else {
                m.error_text = format!(
                    "No permission to write to:\n{path}\n\nThis location requires administrator \
                     rights."
                );
                m.phase = Phase::Error;
            }
        }
        Signal::Cancelled => {
            super::close_window();
            return false;
        }
        Signal::PluginStep => {
            m.busy = false;
            let outcome = QUERIED_STEP.lock().ok().and_then(|mut s| s.take());
            let Some(outcome) = outcome else {
                return false;
            };
            let step = WIZARD.with(|w| {
                w.borrow_mut()
                    .as_mut()
                    .map(|z| z.apply_outcome(outcome, |_| ()))
            });
            match step {
                Some(step) => act_step(m, step, feed),
                None => return false,
            }
        }
        Signal::PluginProgress(v) => {
            m.plugin_progress = (*v).min(100);
        }
    }
    true
}

// ---- Dialogs -------------------------------------------------------------

/// Stays mounted for the window's whole life with `is_open` bound to the model.
/// WinUI only animates a dialog open on the transition, so inserting a fresh
/// already-open one never shows it.
fn dialog(model: &Model, set: &SetState<Model>) -> View {
    let t = tr();
    let (open, text, confirm) = match &model.dialog {
        Some(Dialog::Warn(text)) => (true, text.clone(), false),
        Some(Dialog::ConfirmCancel) => (true, t.get("install.cancel_confirm"), true),
        None => (false, String::new(), false),
    };
    let dismiss = {
        let model = model.clone();
        let set = set.clone();
        move |r: ContentDialogResult| {
            let mut next = model.clone();
            let was_confirm = matches!(next.dialog, Some(Dialog::ConfirmCancel));
            next.dialog = None;
            if was_confirm && r == ContentDialogResult::Primary {
                // Stay up; the worker rolls back, then `Cancelled` closes us.
                super::model::request_cancel();
                next.cancelling = true;
            }
            set.call(next);
        }
    };
    ContentDialog::new()
        .title(t.get("install.msg_caption"))
        // An empty label hides the button, so Yes/No is confirm-only.
        .primary_button_text(if confirm {
            t.get("install.yes")
        } else {
            String::new()
        })
        .close_button_text(if confirm {
            t.get("install.no")
        } else {
            t.get("install.ok")
        })
        .is_open(open)
        .on_closed(dismiss)
        .content(soft_wrap(&text, DIALOG_WRAP_COLS))
}

// ---- Shared predicates ---------------------------------------------------

fn on_bool(
    model: &Model,
    set: &SetState<Model>,
    f: impl Fn(&mut Model, bool) + 'static,
) -> impl Fn(bool) + 'static {
    let model = model.clone();
    let set = set.clone();
    move |v| {
        let mut next = model.clone();
        f(&mut next, v);
        set.call(next);
    }
}

fn on_string(
    model: &Model,
    set: &SetState<Model>,
    f: impl Fn(&mut Model, String) + 'static,
) -> impl Fn(String) + 'static {
    let model = model.clone();
    let set = set.clone();
    move |v| {
        let mut next = model.clone();
        f(&mut next, v);
        set.call(next);
    }
}

fn blocks_install(path: &str) -> bool {
    crate::ui::dest::should_block_nonempty(
        payload().install_dir_restriction,
        config().skip_path,
        &config().default_path.to_string_lossy(),
        path,
    )
}

/// Roughly what fits a default `ContentDialog` at the body type ramp.
const DIALOG_WRAP_COLS: usize = 58;

/// Fold `text` onto lines of at most `cols`, breaking on whitespace.
///
/// `ContentDialog.Content` is a plain string, which WinUI puts in a non-wrapping
/// `TextBlock`, so a long sentence is clipped at the dialog edge. Existing
/// newlines survive as paragraph breaks and over-long words are left intact.
fn soft_wrap(text: &str, cols: usize) -> String {
    let mut out = String::with_capacity(text.len() + text.len() / cols.max(1));
    for (i, para) in text.split('\n').enumerate() {
        if i > 0 {
            out.push('\n');
        }
        let mut width = 0;
        for word in para.split_whitespace() {
            let w = word.chars().count();
            if width == 0 {
                out.push_str(word);
                width = w;
            } else if width + 1 + w <= cols {
                out.push(' ');
                out.push_str(word);
                width += 1 + w;
            } else {
                out.push('\n');
                out.push_str(word);
                width = w;
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{DIALOG_WRAP_COLS, soft_wrap};

    #[test]
    fn wraps_on_whitespace_within_the_column_limit() {
        let wrapped = soft_wrap("aaa bbb ccc ddd", 7);
        assert_eq!(wrapped, "aaa bbb\nccc ddd");
        assert!(wrapped.lines().all(|l| l.chars().count() <= 7));
    }

    #[test]
    fn keeps_existing_newlines_as_paragraph_breaks() {
        assert_eq!(soft_wrap("one\n\ntwo", 20), "one\n\ntwo");
    }

    #[test]
    fn never_splits_a_word_longer_than_the_limit() {
        assert_eq!(soft_wrap("short verylongtoken", 5), "short\nverylongtoken");
    }

    #[test]
    fn folds_every_localized_dialog_string() {
        const KEYS: &[&str] = &[
            "install.cancel_confirm",
            "install.must_accept",
            "install.err_no_path",
            "install.path_not_empty",
            "install.field_required",
            "install.perm_denied_path",
        ];
        for lang in ["en", "fr", "it"] {
            let t = common::i18n::Translator::for_lang(lang);
            for key in KEYS {
                let wrapped = soft_wrap(&t.get(key), DIALOG_WRAP_COLS);
                for line in wrapped.lines() {
                    // Only a single unbreakable token may exceed the limit.
                    assert!(
                        line.chars().count() <= DIALOG_WRAP_COLS
                            || line.split_whitespace().count() == 1,
                        "{lang}/{key}: line too long: {line:?}"
                    );
                }
            }
        }
    }
}

// ---- Dev-only preview ----------------------------------------------------

#[cfg(debug_assertions)]
thread_local! {
    /// The `--preview <view>` argument, empty for a real run.
    static PREVIEW_VIEW: std::cell::RefCell<String> =
        const { std::cell::RefCell::new(String::new()) };
}

#[cfg(debug_assertions)]
pub(super) fn set_preview_phase(view: &str) {
    PREVIEW_VIEW.with(|v| *v.borrow_mut() = view.to_string());
}

/// A `-patch` suffix (`choose-patch`) previews the patch subheader.
#[cfg(debug_assertions)]
fn preview_phase() -> Option<Phase> {
    PREVIEW_VIEW.with(|v| {
        let v = v.borrow();
        if v.is_empty() {
            return None;
        }
        Some(match v.split('-').next().unwrap_or(&v) {
            "choose" => Phase::Choose,
            "plugin" => Phase::Plugin,
            "progress" => Phase::Progress,
            "done" => Phase::Done,
            "error" => Phase::Error,
            _ => Phase::License,
        })
    })
}

#[cfg(debug_assertions)]
fn apply_preview(m: &mut Model, phase: Phase, feed: &Feed) {
    m.phase = phase;
    match phase {
        // The canned wizard steps synchronously, so this lands on the page.
        Phase::Plugin => begin_plugin_wizard(m, feed),
        // Progress has its own hook, so seed it through the worker's setter.
        Phase::Progress => feed.progress.call(Progress {
            done: 7_700_000,
            total: 12_345_678,
            name: crate::ui::SAMPLE_FILE.to_string(),
        }),
        Phase::Done => {
            feed.progress.call(Progress {
                done: 12_345_678,
                total: 12_345_678,
                name: String::new(),
            });
            m.launch = true;
        }
        Phase::Error => {
            m.error_text =
                "Sample error: the disk became full while writing bin/app.exe.".to_string();
        }
        _ => {}
    }
}
