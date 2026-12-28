// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Gaëtan Dezeiraud, Louis Pinaud

mod dest;
mod helpers;
mod license_markdown;
pub mod minimal;
pub mod win32;
pub mod winui;
mod wizard_engine;

use crate::payload::LoadedPayload;
use anyhow::{Result, bail};
#[cfg(debug_assertions)]
use common::model::install_dir_restriction::InstallDirRestriction;
use common::model::installer_payload::InstallerPayload;
#[cfg(debug_assertions)]
use common::model::launch_option::LaunchOption;
#[cfg(debug_assertions)]
use common::model::manifest::Manifest;
use common::model::page_step::PageStep;
#[cfg(debug_assertions)]
use common::model::payload_kind::PayloadKind;
use common::model::plugin_page::PluginInputs;
use common::model::plugin_page::PluginPage;
use common::model::plugin_widget::PluginWidget;
use std::path::PathBuf;
use std::sync::OnceLock;

#[cfg(feature = "hintway")]
pub fn backend_name() -> &'static str {
    if winui::available() { "winui" } else { "win32" }
}

/// What the UI was started with; set once, before its window opens.
struct Config {
    loaded: LoadedPayload,
    /// Where the Choose page starts, and the target when it is skipped.
    default_path: PathBuf,
    launch: bool,
    skip_license: bool,
    skip_path: bool,
}

static CONFIG: OnceLock<Config> = OnceLock::new();

fn config() -> &'static Config {
    CONFIG.get().expect("set before the window opens")
}

fn payload() -> &'static InstallerPayload {
    &config().loaded.payload
}

fn tr() -> common::i18n::Translator {
    common::i18n::Translator::for_lang(common::i18n::current_lang())
}

pub fn run_wizard(
    loaded: LoadedPayload,
    default_path: PathBuf,
    launch: bool,
    already_installed: bool,
    ui_plugins: Option<crate::extract::UiPlugins>,
) -> Result<()> {
    let _ = CONFIG.set(Config {
        default_path,
        launch,
        skip_license: loaded.payload.skip_license,
        // An existing install fixes the target folder: a patch must land there
        // and a reinstall must not make a second copy. So Choose is always
        // skipped then; `default_path` is already the prior folder.
        skip_path: loaded.payload.skip_path || already_installed,
        loaded,
    });
    if winui::available() {
        winui::run(ui_plugins)
    } else {
        win32::run(ui_plugins)
    }
}

pub fn run_minimal(loaded: LoadedPayload, install_dir: PathBuf, launch: bool) -> Result<()> {
    let _ = CONFIG.set(Config {
        loaded,
        default_path: install_dir,
        launch,
        skip_license: true,
        skip_path: true,
    });
    if winui::available() {
        winui::run_minimal()
    } else {
        minimal::run()
    }
}

/// A payload-relative path the way Windows shows one (`bin\app.exe`). The
/// progress line ellipsizes it in the middle and keeps what follows the last
/// `\` (the file name) whole.
pub(crate) fn display_path(rel: &str) -> String {
    rel.replace('/', "\\")
}

/// Dev-only: a deep file so `--preview` shows the progress line's ellipsis.
#[cfg(debug_assertions)]
pub(crate) const SAMPLE_FILE: &str = "resources/app/node_modules/@company/design-system/dist/components/data-grid/locales/fr-FR/messages.json";

/// Dev-only: render one view with sample data. A `-win32` suffix picks the
/// native renderer, to compare both where WinUI is available.
#[cfg(debug_assertions)]
pub fn preview(view: &str) -> Result<()> {
    let (view, winui) = match view.strip_suffix("-win32") {
        Some(view) => (view, false),
        None => (view, winui::available()),
    };
    let _ = CONFIG.set(Config {
        loaded: LoadedPayload::preview(sample_payload(view))?,
        default_path: r"C:\Program Files\Sample App".into(),
        launch: true,
        skip_license: false,
        skip_path: false,
    });
    if winui {
        winui::preview(view)
    } else if view == "minimal" {
        minimal::preview()
    } else {
        win32::preview(view)
    }
}

/// Fill one page's answers from each widget's declared default, for the
/// non-interactive paths (`--silent` / compact upgrade UI) where there is no form
/// to fill. A required text/choice with no usable default is an error (the user
/// must run the interactive installer). Keys are `"<page_id>.<widget_id>"`.
fn page_defaults(page: &PluginPage, plugin: &str) -> Result<PluginInputs> {
    let mut out = PluginInputs::new();
    for w in &page.widgets {
        let (id, value) = match w {
            PluginWidget::Label { .. } | PluginWidget::Progress { .. } => continue,
            PluginWidget::Text {
                id,
                default,
                required,
                ..
            } => {
                if *required && default.trim().is_empty() {
                    bail!(
                        "plugin '{plugin}' page '{}' field '{id}' is required but has no \
                         default; run the interactive installer",
                        page.id
                    );
                }
                (id, default.clone())
            }
            PluginWidget::Checkbox { id, default, .. } => {
                (id, if *default { "true" } else { "false" }.to_string())
            }
            PluginWidget::SingleChoice {
                id,
                options,
                default,
                required,
                ..
            } => {
                let value = if !default.is_empty() {
                    default.clone()
                } else if let Some(first) = options.first() {
                    first.value.clone()
                } else if *required {
                    bail!(
                        "plugin '{plugin}' page '{}' choice '{id}' is required but has no \
                         options; run the interactive installer",
                        page.id
                    );
                } else {
                    String::new()
                };
                (id, value)
            }
            PluginWidget::MultiChoice {
                id,
                default,
                required,
                ..
            } => {
                if *required && default.is_empty() {
                    bail!(
                        "plugin '{plugin}' page '{}' choice '{id}' is required but has no \
                         default; run the interactive installer",
                        page.id
                    );
                }
                (id, default.join(","))
            }
        };
        out.insert(format!("{}.{}", page.id, id), value);
    }
    Ok(out)
}

/// Headless (`--silent` / compact UI) plugin-page answers: drive each plugin's
/// step loop, filling every page from its defaults until `Done`. Empty when no
/// plugin contributes pages; errors when a required field has no default (or a
/// gate keeps rejecting the defaults).
pub fn headless_plugin_inputs(
    loaded: &crate::payload::LoadedPayload,
    install_dir: &std::path::Path,
) -> Result<common::plugin::InputsByPlugin> {
    let self_exe = std::env::current_exe()?;
    let Some(ui) = crate::extract::extract_ui_plugins(
        &loaded.payload,
        install_dir,
        &self_exe,
        loaded.archive(),
    ) else {
        return Ok(common::plugin::InputsByPlugin::default());
    };

    const MAX_STEPS: usize = 100;
    let mut out = common::plugin::InputsByPlugin::new();
    for (entry, dll) in &ui.plugins {
        let mut answers = PluginInputs::new();
        let mut done = false;
        for _ in 0..MAX_STEPS {
            let answers_json = serde_json::to_string(&answers)?;
            match common::plugin::query_step(&ui.self_exe, &ui.base_ctx, entry, dll, &answers_json)?
            {
                PageStep::Done => {
                    done = true;
                    break;
                }
                PageStep::Page { page, .. } => {
                    if page.buttons {
                        answers.extend(page_defaults(&page, &entry.name)?);
                    }
                    // buttons:false = auto-run page; `up` runs in install pipeline, skip here.
                }
            }
        }
        if !done {
            bail!(
                "plugin '{}' did not finish in {MAX_STEPS} page steps headless (a validation \
                 gate may be rejecting the defaults); run the interactive installer",
                entry.name
            );
        }
        if !answers.is_empty() {
            out.insert(entry.name.clone(), answers);
        }
    }
    Ok(out)
}

/// Dev-only sample payload so `--preview` can render a view without a real,
/// signed installer payload. `view` may contain `patch` to preview the patch
/// subheader; otherwise a full install is described.
#[cfg(debug_assertions)]
fn sample_payload(view: &str) -> InstallerPayload {
    let is_patch = view.contains("patch");
    InstallerPayload {
        kind: if is_patch {
            PayloadKind::Patch
        } else {
            PayloadKind::Full
        },
        product: "Sample App".to_string(),
        product_id: "SampleApp".to_string(),
        publisher: "Acme Corp".to_string(),
        hintway_tenant_id: None,
        from_version: is_patch.then(|| "1.1.0".to_string()),
        to_version: "1.2.0".to_string(),
        payload_blake3: String::new(),
        manifest: Manifest {
            version: "1.2.0".to_string(),
            exe: Some("bin/app.exe".to_string()),
            files: std::collections::HashMap::new(),
            deleted_files: Vec::new(),
            full_size: 12_345_678,
            features: Vec::new(),
            default_features: Vec::new(),
            feature_mode: Default::default(),
        },
        license_text: view.starts_with("license").then(|| {
            "# Terms and Conditions\n\n\
             ## Markdown rendering demonstration\n\n\
             This sample agreement contains **bold text**, *italic text* and `inline code`. \
             Visit the [project website](https://example.com) for a clickable link example.\n\n\
             > By continuing, you confirm that you have read this quotation.\n\
             > It can span multiple lines.\n\n\
             ### Your obligations\n\n\
             1. Read these terms and conditions.\n\
             2. Follow these rules:\n   \
                - use the software responsibly;\n   \
                - keep a backup of your data.\n\
             3. Accept the terms or close this window.\n\n\
             ---\n\n\
             #### Additional information\n\n\
             - `.txt` and `.md` files use exactly the same rendering path.\n\
             - Images are ignored and tables remain plain text.\n\n\
             ##### Small level-five heading\n\n\
             ###### Small level-six heading\n\n\
             End of the sample license."
                .to_string()
        }),
        license_texts: Default::default(),
        associations: Vec::new(),
        shortcuts: Vec::new(),
        force_reinstall: false,
        purge_unknown_files: false,
        skip_license: false,
        skip_path: false,
        allow_force_path_window_state: false,
        install_dir_restriction: InstallDirRestriction::Enforce,
        uninstall_dir_policy: Default::default(),
        default_install_dir: None,
        upgrade_minimal_ui: false,
        show_uninstall_complete: false,
        launch_option: LaunchOption::Checked,
        registry: Vec::new(),
        plugins: Vec::new(),
        active_features: Vec::new(),
    }
}

/// Dev-only: a canned page exercises the dynamic renderer with no real plugin.
#[cfg(debug_assertions)]
fn sample_step() -> common::model::page_step::PageStep {
    use common::model::choice_option::ChoiceOption;
    use common::model::choice_style::ChoiceStyle;

    PageStep::Page {
        page: PluginPage {
            id: "region".into(),
            title: "Choose your country".into(),
            subtitle: "Sample plugin page (preview)".into(),
            widgets: vec![
                PluginWidget::Label {
                    id: String::new(),
                    text: "Where will you use this app?".into(),
                },
                PluginWidget::SingleChoice {
                    id: "country".into(),
                    label: "Country".into(),
                    options: vec![
                        ChoiceOption {
                            label: "France".into(),
                            value: "FR".into(),
                        },
                        ChoiceOption {
                            label: "DOM-TOM".into(),
                            value: "DOM".into(),
                        },
                        ChoiceOption {
                            label: "Other".into(),
                            value: "XX".into(),
                        },
                    ],
                    style: ChoiceStyle::Radio,
                    default: "FR".into(),
                    required: true,
                },
                PluginWidget::Text {
                    id: "license".into(),
                    label: "License key".into(),
                    default: String::new(),
                    required: false,
                    placeholder: "optional".into(),
                    password: true,
                    number: false,
                    multiline: false,
                },
                PluginWidget::MultiChoice {
                    id: "addons".into(),
                    label: "Optional add-ons".into(),
                    options: vec![
                        ChoiceOption {
                            label: "Documentation".into(),
                            value: "docs".into(),
                        },
                        ChoiceOption {
                            label: "Samples".into(),
                            value: "samples".into(),
                        },
                    ],
                    default: vec!["docs".into()],
                    required: false,
                },
            ],
            buttons: true,
        },
        notice: String::new(),
        back: true,
    }
}

#[cfg(test)]
mod tests {
    use super::page_defaults;
    use common::model::choice_option::ChoiceOption;
    use common::model::choice_style::ChoiceStyle;
    use common::model::plugin_page::PluginPage;
    use common::model::plugin_widget::PluginWidget;

    fn page(widgets: Vec<PluginWidget>) -> PluginPage {
        PluginPage {
            id: "p".into(),
            title: "T".into(),
            subtitle: String::new(),
            widgets,
            buttons: true,
        }
    }

    #[test]
    fn defaults_fill_each_widget() {
        let pg = page(vec![
            PluginWidget::Checkbox {
                id: "news".into(),
                label: "n".into(),
                default: true,
            },
            PluginWidget::SingleChoice {
                id: "country".into(),
                label: "c".into(),
                options: vec![
                    ChoiceOption {
                        label: "France".into(),
                        value: "FR".into(),
                    },
                    ChoiceOption {
                        label: "DOM".into(),
                        value: "DOM".into(),
                    },
                ],
                style: ChoiceStyle::Radio,
                default: String::new(),
                required: true,
            },
            PluginWidget::Text {
                id: "ref".into(),
                label: "r".into(),
                default: "x".into(),
                required: false,
                placeholder: String::new(),
                password: false,
                number: false,
                multiline: false,
            },
            PluginWidget::MultiChoice {
                id: "addons".into(),
                label: "a".into(),
                options: vec![
                    ChoiceOption {
                        label: "Docs".into(),
                        value: "docs".into(),
                    },
                    ChoiceOption {
                        label: "Samples".into(),
                        value: "samples".into(),
                    },
                ],
                default: vec!["docs".into(), "samples".into()],
                required: false,
            },
        ]);
        let m = page_defaults(&pg, "plug").unwrap();
        assert_eq!(m["p.news"], "true");
        assert_eq!(m["p.country"], "FR"); // empty default -> first option
        assert_eq!(m["p.ref"], "x");
        assert_eq!(m["p.addons"], "docs,samples"); // defaults joined
    }

    #[test]
    fn required_text_without_default_errors() {
        let pg = page(vec![PluginWidget::Text {
            id: "key".into(),
            label: "k".into(),
            default: String::new(),
            required: true,
            placeholder: String::new(),
            password: false,
            number: false,
            multiline: false,
        }]);
        assert!(page_defaults(&pg, "plug").is_err());
    }
}
