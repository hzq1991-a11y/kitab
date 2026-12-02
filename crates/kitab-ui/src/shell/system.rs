// SPDX-License-Identifier: AGPL-3.0-or-later

//! The workspace's side of Settings › File types, Advanced and About: file
//! association status, cache and history clearing, database upkeep. Everything
//! that touches the disk or the registry runs off the UI thread.
//!
//! The update check that used to live here was removed in this fork (D29): the
//! app is too far from upstream for its releases to be installable.

use super::Workspace;
use crate::settings_view::Section;
use crate::style::Style;
use gpui::{AppContext, Context, Window};

/// The running version (the workspace's one version, AGENTS.md).
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

impl Workspace {
    // ── settings pages ──

    /// Load what File types and Advanced show (registry, database size) when
    /// one of them opens.
    pub(crate) fn load_system_info(&mut self, section: Section, cx: &mut Context<Self>) {
        match section {
            Section::FileTypes => {
                cx.spawn(async move |this, cx| {
                    let status = cx
                        .background_spawn(async { kitab_os::assoc::status() })
                        .await;
                    let _ = this.update(cx, |ws, cx| {
                        ws.system.types = Some(status);
                        cx.notify();
                    });
                })
                .detach();
            }
            Section::Advanced => {
                self.load_db_size(cx);
                self.load_cli_status(cx);
            }
            Section::Signing => self.load_trusted(cx),
            Section::Library => self.load_watched(cx),
            _ => {}
        }
    }

    fn load_watched(&mut self, cx: &mut Context<Self>) {
        let library = self.library.clone();
        cx.spawn(async move |this, cx| {
            let list = cx
                .background_spawn(async move { library.watched_folders() })
                .await;
            let _ = this.update(cx, |ws, cx| {
                ws.system.watched = Some(list);
                cx.notify();
            });
        })
        .detach();
    }

    /// Library › Add folder…: watch a folder and look in it now.
    pub(crate) fn watch_folder(&mut self, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Watch".into()),
        });
        let library = self.library.clone();
        cx.spawn(async move |this, cx| {
            let picked = rx.await;
            // The picker couldn't open (Linux without a desktop portal): say so.
            if matches!(picked, Ok(Err(_)) | Err(_)) {
                let _ = this.update(cx, |ws, cx| ws.picker_failed(cx));
            }
            let Ok(Ok(Some(mut picked))) = picked else {
                return;
            };
            let Some(dir) = picked.pop() else { return };
            let name = dir
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| dir.display().to_string());
            let _ = this.update(cx, |ws, cx| {
                ws.shelves.scanning = true;
                ws.toast(format!("Looking in {name}…"), false, None, cx);
                cx.notify();
            });
            let added = cx
                .background_spawn(async move {
                    library.watch_folder(&dir);
                    library.scan_watched()
                })
                .await;
            let _ = this.update(cx, |ws, cx| {
                ws.shelves.scanning = false;
                let what = match added {
                    0 => "no new documents".to_string(),
                    1 => "1 new document, on Home under All".to_string(),
                    n => format!("{n} new documents, on Home under All"),
                };
                ws.toast(format!("Watching {name}: {what}."), false, None, cx);
                ws.load_watched(cx);
                ws.refresh_shelves(cx);
            });
        })
        .detach();
    }

    /// Ask before removing a watched folder (`None` cancels).
    pub(crate) fn ask_unwatch(&mut self, path: Option<std::path::PathBuf>, cx: &mut Context<Self>) {
        self.system.confirm_unwatch = path;
        cx.notify();
    }

    pub(crate) fn unwatch_folder(&mut self, path: std::path::PathBuf, cx: &mut Context<Self>) {
        self.system.confirm_unwatch = None;
        let library = self.library.clone();
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| path.display().to_string());
        cx.spawn(async move |this, cx| {
            let gone = cx
                .background_spawn(async move { library.unwatch_folder(&path) })
                .await;
            let _ = this.update(cx, |ws, cx| {
                let what = match gone {
                    0 => "no documents left your library".to_string(),
                    1 => "1 document left your library".to_string(),
                    n => format!("{n} documents left your library"),
                };
                ws.toast(format!("Stopped watching {name}: {what}."), false, None, cx);
                ws.load_watched(cx);
                ws.refresh_shelves(cx);
            });
        })
        .detach();
        cx.notify();
    }

    fn load_trusted(&mut self, cx: &mut Context<Self>) {
        let engine = self.engine.clone();
        cx.spawn(async move |this, cx| {
            let list = cx
                .background_spawn(async move { engine.trusted_certs() })
                .await;
            let _ = this.update(cx, |ws, cx| {
                ws.system.trusted = Some(list);
                cx.notify();
            });
        })
        .detach();
    }

    /// The trust list changed: list it again, and verify every open tab's
    /// signatures again.
    fn trust_changed(&mut self, cx: &mut Context<Self>) {
        self.load_trusted(cx);
        for tab in self.tabs.clone() {
            tab.update(cx, |r, cx| r.check_signatures(cx));
        }
    }

    /// Signing › Add certificate…: pick PEM or DER files and trust them.
    pub(crate) fn add_trusted_cert(&mut self, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some("Trust".into()),
        });
        let engine = self.engine.clone();
        cx.spawn(async move |this, cx| {
            let picked = rx.await;
            // The picker couldn't open (Linux without a desktop portal): say so.
            if matches!(picked, Ok(Err(_)) | Err(_)) {
                let _ = this.update(cx, |ws, cx| ws.picker_failed(cx));
            }
            let Ok(Ok(Some(paths))) = picked else {
                return;
            };
            let result = cx
                .background_spawn(async move {
                    let mut added = Vec::new();
                    for p in paths {
                        added.extend(engine.trust_cert(&p)?);
                    }
                    Ok::<_, String>(added)
                })
                .await;
            let _ = this.update(cx, |ws, cx| {
                match result {
                    Ok(added) if added.len() == 1 => {
                        ws.toast(format!("Trusted {}.", added[0]), false, None, cx)
                    }
                    Ok(added) => ws.toast(
                        format!("Trusted {} certificates.", added.len()),
                        false,
                        None,
                        cx,
                    ),
                    Err(e) => ws.toast(format!("Couldn't trust it: {e}"), true, None, cx),
                }
                ws.trust_changed(cx);
            });
        })
        .detach();
    }

    /// Signing › Remove: stop trusting one certificate.
    pub(crate) fn untrust_cert(&mut self, path: std::path::PathBuf, cx: &mut Context<Self>) {
        let engine = self.engine.clone();
        cx.spawn(async move |this, cx| {
            let r = cx
                .background_spawn(async move { engine.untrust_cert(&path) })
                .await;
            let _ = this.update(cx, |ws, cx| {
                if let Err(e) = r {
                    ws.toast(format!("Couldn't remove it: {e}"), true, None, cx);
                }
                ws.trust_changed(cx);
            });
        })
        .detach();
    }

    fn load_db_size(&mut self, cx: &mut Context<Self>) {
        let library = self.library.clone();
        cx.spawn(async move |this, cx| {
            let size = cx
                .background_spawn(async move { library.size_bytes() })
                .await;
            let _ = this.update(cx, |ws, cx| {
                ws.system.db_size = size;
                cx.notify();
            });
        })
        .detach();
    }

    /// Advanced › Command line: whether this install has the `kitab`
    /// command and whether terminals find it (a file check and a registry
    /// read, off the UI thread).
    fn load_cli_status(&mut self, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            let status = cx
                .background_spawn(async {
                    crate::settings_view::CliStatus {
                        available: kitab_os::cli_path::cli_exe().is_some(),
                        on_path: kitab_os::cli_path::cli_on_path(),
                    }
                })
                .await;
            let _ = this.update(cx, |ws, cx| {
                ws.system.cli = Some(status);
                cx.notify();
            });
        })
        .detach();
    }

    /// File types › Right-click tools: add Kitab's tools to the file
    /// manager's menu, or take them off (off the UI thread).
    pub(crate) fn set_right_click_tools(&mut self, on: bool, cx: &mut Context<Self>) {
        self.change_style(&|s: &mut crate::style::Style| s.context_menu = Some(on), cx);
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move { kitab_os::context_menu::sync(on) })
                .await;
            let _ = this.update(cx, |ws, cx| match result {
                Ok(()) if on => ws.toast(
                    crate::i18n::tr("Kitab's tools are in the right-click menu."),
                    false,
                    None,
                    cx,
                ),
                Ok(()) => ws.toast(
                    crate::i18n::tr("Kitab's tools are off the right-click menu."),
                    false,
                    None,
                    cx,
                ),
                Err(e) => {
                    log::warn!("right-click tools: {e}");
                    ws.toast(
                        crate::i18n::tr("Couldn't change the right-click menu."),
                        true,
                        None,
                        cx,
                    )
                }
            });
        })
        .detach();
    }

    /// Advanced › Command line: put the `kitab` command on the user's PATH
    /// or take it off, then show where it stands now.
    pub(crate) fn set_cli_on_path(&mut self, on: bool, cx: &mut Context<Self>) {
        // The switch moves at once; the status read afterwards confirms it.
        if let Some(c) = self.system.cli.as_mut() {
            c.on_path = on;
        }
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move { kitab_os::cli_path::set_cli_on_path(on) })
                .await;
            let _ = this.update(cx, |ws, cx| {
                match result {
                    Ok(()) if on => ws.toast(
                        crate::i18n::tr("The kitab command is on. Open a new terminal to use it."),
                        false,
                        None,
                        cx,
                    ),
                    Ok(()) => ws.toast(
                        crate::i18n::tr("The kitab command is off."),
                        false,
                        None,
                        cx,
                    ),
                    Err(e) => {
                        log::warn!("kitab command on PATH: {e}");
                        ws.toast(
                            crate::i18n::tr("Couldn't change the kitab command."),
                            true,
                            None,
                            cx,
                        )
                    }
                }
                ws.load_cli_status(cx);
            });
        })
        .detach();
    }

    /// File types › Set up (one row): register that format only, then show
    /// the system's default-apps page so the user can pick Kitab for it.
    pub(crate) fn set_up_type(&mut self, index: usize, cx: &mut Context<Self>) {
        let name = kitab_os::assoc::FILE_TYPES
            .get(index)
            .map_or("file", |t| t.description);
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move {
                    let r = kitab_os::assoc::register_one(index);
                    (r, kitab_os::assoc::status())
                })
                .await;
            let _ = this.update(cx, |ws, cx| {
                let (r, status) = result;
                ws.system.types = Some(status);
                match r {
                    Ok(()) => {
                        ws.open_default_apps(cx);
                        let ask = if kitab_os::assoc::DEFAULTS_PAGE.is_empty() {
                            ""
                        } else {
                            " Pick Kitab for it in Default apps."
                        };
                        ws.toast(
                            format!("Kitab is set up for {name}s.{ask}"),
                            false,
                            None,
                            cx,
                        );
                    }
                    Err(e) => ws.toast(format!("Couldn't set up {name}s: {e}"), true, None, cx),
                }
            });
        })
        .detach();
    }

    /// File types › Remove: take Kitab's file types and thumbnails off this
    /// account.
    pub(crate) fn unregister_types(&mut self, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            let status = cx
                .background_spawn(async {
                    kitab_os::assoc::unregister();
                    kitab_os::assoc::status()
                })
                .await;
            let _ = this.update(cx, |ws, cx| {
                ws.system.types = Some(status);
                ws.toast("Kitab no longer opens these files.", false, None, cx);
            });
        })
        .detach();
    }

    /// File types › Default apps: the system's page.
    pub(crate) fn open_default_apps(&mut self, cx: &mut Context<Self>) {
        let page = kitab_os::assoc::defaults_page();
        if !page.is_empty() {
            cx.open_url(page);
        }
    }

    /// The window went to the background: if it's still there in a little
    /// while, MuPDF trims its cache (decoded fonts and images), which costs
    /// nothing you can see, and hidden tabs keep only small stand-ins of
    /// their pages. The tabs showing keep theirs, so nothing redraws later.
    pub(crate) fn release_when_idle(&mut self, cx: &mut Context<Self>) {
        const AFTER: std::time::Duration = std::time::Duration::from_secs(20);
        self.after(AFTER, cx, |ws, cx| {
            if ws.window_active {
                return;
            }
            // MuPDF's store, and the sharp pages of the tab left last (it
            // keeps a small stand-in of them). The tabs showing keep their
            // rendered pages, so coming back to the window never redraws
            // them (that showed as flicker).
            let shown = ws.shown_tab;
            let split = ws.tools.split.clone();
            for t in ws.tabs.clone() {
                if Some(t.entity_id()) != shown && split.as_ref() != Some(&t) {
                    t.update(cx, |r, cx| r.park(false, cx));
                }
            }
            let engine = ws.engine.clone();
            cx.background_spawn(async move { engine.shrink_caches() })
                .detach();
        });
    }

    /// Advanced › Clear cached pages: every tab's rendered pages, and the
    /// engine's decoded fonts and images. Visible pages render again.
    pub(crate) fn clear_caches(&mut self, cx: &mut Context<Self>) {
        for tab in self.tabs.clone() {
            tab.update(cx, |r, cx| r.drop_cached_pages(cx));
        }
        self.home.drop_covers();
        let engine = self.engine.clone();
        cx.background_spawn(async move { engine.shrink_caches() })
            .detach();
        self.toast("Cached pages cleared.", false, None, cx);
    }

    /// Advanced › Clear reading history, after the row's confirmation.
    pub(crate) fn clear_history(&mut self, cx: &mut Context<Self>) {
        self.system.confirm_clear = false;
        self.closed.clear();
        let library = self.library.clone();
        cx.spawn(async move |this, cx| {
            let ok = cx
                .background_spawn(async move { library.clear_history() })
                .await;
            let _ = this.update(cx, |ws, cx| {
                if ok {
                    ws.refresh_recent(cx);
                    ws.toast("Reading history cleared.", false, None, cx);
                } else {
                    ws.toast("Couldn't clear the history.", true, None, cx);
                }
            });
        })
        .detach();
        cx.notify();
    }

    pub(crate) fn ask_restore_defaults(&mut self, ask: bool, cx: &mut Context<Self>) {
        self.system.confirm_reset = ask;
        cx.notify();
    }

    /// Advanced › Restore default settings: every setting as Kitab comes,
    /// saved at once. The library, marks and tabs aren't settings and stay.
    pub(crate) fn restore_defaults(&mut self, cx: &mut Context<Self>) {
        if self.themes.is_empty() {
            self.themes = kitab_theme::builtin_all().unwrap_or_default();
        }
        let defaults = crate::settings::Settings::default();
        let theme = self.themes.iter().find(|t| t.id == defaults.theme).cloned();
        self.change_style(
            &move |st: &mut Style| {
                let theme = theme.clone().unwrap_or_else(|| st.base_theme().clone());
                *st = Style::from_settings(theme, &defaults);
            },
            cx,
        );
        self.system.confirm_reset = false;
        self.focus_sidebar = false;
        self.toast("Settings are back to their defaults.", false, None, cx);
        cx.notify();
    }

    /// Settings › Reading › Private reading. Turning it on says what it
    /// does first, and only goes ahead on the user's yes; turning it off is
    /// immediate.
    pub(crate) fn toggle_private(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if Style::get(cx).private {
            self.change_style(&|s: &mut Style| s.private = false, cx);
            self.toast(
                "Private reading is off. Kitab remembers what you read again.",
                false,
                None,
                cx,
            );
            return;
        }
        let answer = window.prompt(
            gpui::PromptLevel::Info,
            "Turn on Private reading?",
            Some(
                "While it's on, Kitab doesn't remember what you open:\n\n\
                 • Your tabs aren't reopened: Kitab starts on Home every time.\n\
                 • Files you open don't appear in Recent, Continue reading or the library.\n\
                 • No reading position, reading time or search index is saved for them.\n\
                 • Bookmarks and highlights you add last until you close the file. In a PDF, \
                 Save writes highlights into the file itself, and Kitab asks before closing one with unsaved highlights.\n\n\
                 What Kitab remembered before stays; to remove it, use Settings › Advanced › Clear history. \
                 Kitab changes your files only when you save them.",
            ),
            &["Turn on Private reading", "Cancel"],
            cx,
        );
        cx.spawn_in(window, async move |this, cx| {
            if answer.await.ok() == Some(0) {
                let _ = this.update(cx, |ws, cx| {
                    ws.change_style(&|s: &mut Style| s.private = true, cx);
                    ws.toast(
                        "Private reading is on. Nothing you open is remembered.",
                        false,
                        None,
                        cx,
                    );
                });
            }
        })
        .detach();
    }

    pub(crate) fn ask_clear_history(&mut self, ask: bool, cx: &mut Context<Self>) {
        self.system.confirm_clear = ask;
        cx.notify();
    }

    /// Advanced › Optimize: compact the library database.
    pub(crate) fn optimize_db(&mut self, cx: &mut Context<Self>) {
        let library = self.library.clone();
        cx.spawn(async move |this, cx| {
            let sizes = cx.background_spawn(async move { library.optimize() }).await;
            let _ = this.update(cx, |ws, cx| match sizes {
                Some((before, after)) => {
                    ws.system.db_size = Some(after);
                    ws.toast(
                        format!(
                            "Database optimized: {} → {}.",
                            crate::reader::human_size(before),
                            crate::reader::human_size(after)
                        ),
                        false,
                        None,
                        cx,
                    );
                }
                None => ws.toast("Couldn't optimize the database.", true, None, cx),
            });
        })
        .detach();
    }

    /// Advanced › Back up (GitHub #40): pick where, then write the backup.
    pub(crate) fn back_up(&mut self, cx: &mut Context<Self>) {
        if self.system.backup_busy {
            return;
        }
        let dir = dirs_documents();
        let name = format!("Kitab backup {}.zip", kitab_os::local_today());
        let rx = cx.prompt_for_new_path(&dir, Some(&name));
        let library = self.library.clone();
        cx.spawn(async move |this, cx| {
            let picked = rx.await;
            if matches!(picked, Ok(Err(_)) | Err(_)) {
                let _ = this.update(cx, |ws, cx| ws.picker_failed(cx));
            }
            let Ok(Ok(Some(mut out))) = picked else {
                return;
            };
            if out.extension().is_none() {
                out.set_extension("zip");
            }
            let _ = this.update(cx, |ws, cx| {
                ws.system.backup_busy = true;
                cx.notify();
            });
            let target = out.clone();
            let done = cx
                .background_spawn(async move { library.back_up(&target) })
                .await;
            let _ = this.update(cx, |ws, cx| {
                ws.system.backup_busy = false;
                match done {
                    Ok(()) => {
                        let name = out
                            .file_name()
                            .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
                        ws.toast(format!("Backed up to {name}."), false, None, cx);
                    }
                    Err(e) => ws.toast(e, true, None, cx),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Advanced › Restore: pick a backup, check it and get it ready for the
    /// next start.
    pub(crate) fn restore_backup(&mut self, cx: &mut Context<Self>) {
        if self.system.backup_busy {
            return;
        }
        let rx = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Restore".into()),
        });
        let library = self.library.clone();
        cx.spawn(async move |this, cx| {
            let picked = rx.await;
            if matches!(picked, Ok(Err(_)) | Err(_)) {
                let _ = this.update(cx, |ws, cx| ws.picker_failed(cx));
            }
            let Ok(Ok(Some(mut picked))) = picked else {
                return;
            };
            let Some(from) = picked.pop() else { return };
            let _ = this.update(cx, |ws, cx| {
                ws.system.backup_busy = true;
                cx.notify();
            });
            let staged = cx
                .background_spawn(async move { library.stage_restore(&from) })
                .await;
            let _ = this.update(cx, |ws, cx| {
                ws.system.backup_busy = false;
                match staged {
                    Ok(info) => {
                        ws.system.restore_ready = Some(info);
                        ws.toast(
                            "The backup is ready. Quit Kitab and open it again to finish restoring.",
                            false,
                            None,
                            cx,
                        );
                    }
                    Err(e) => ws.toast(e, true, None, cx),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Advanced › Restore is ready › Cancel.
    pub(crate) fn cancel_restore(&mut self, cx: &mut Context<Self>) {
        self.system.restore_ready = None;
        let library = self.library.clone();
        cx.background_spawn(async move { library.cancel_restore() })
            .detach();
        cx.notify();
    }

    /// Advanced › Restore is ready › Quit now: as Quit does (asking about
    /// unsaved changes first). The restore happens at the next start.
    pub(crate) fn quit_for_restore(&mut self, cx: &mut Context<Self>) {
        cx.defer(|cx| {
            if let Some(w) = cx
                .active_window()
                .or_else(|| cx.windows().into_iter().next())
            {
                let _ = w.update(cx, |_, window, cx| {
                    window.dispatch_action(Box::new(super::menu_bar::Quit), cx);
                });
            }
        });
    }

    /// Advanced › Data folder: show it in the file manager.
    pub(crate) fn open_data_folder(&mut self, cx: &mut Context<Self>) {
        if let Some(dir) = kitab_os::data_dir() {
            cx.background_spawn(async move {
                let _ = kitab_os::reveal_in_folder(&dir);
            })
            .detach();
        }
    }

    // ── keymap.json ──

    /// Read keymap.json off the UI thread and apply it if it changed since
    /// the last read (start-up, and whenever the window comes to the front).
    pub(super) fn load_keymap(&mut self, cx: &mut Context<Self>) {
        let Some(path) = kitab_os::data_dir().map(|d| d.join("keymap.json")) else {
            return;
        };
        let known = self.keymap_mtime;
        cx.spawn(async move |this, cx| {
            let read = cx
                .background_spawn(async move {
                    let meta = std::fs::metadata(&path).ok();
                    let mtime = meta.as_ref().and_then(|m| m.modified().ok());
                    if mtime == known {
                        return None;
                    }
                    let text = match meta {
                        Some(m) if m.len() > crate::keymap::MAX_BYTES => {
                            Some(Err("the file is too big".to_string()))
                        }
                        Some(_) => Some(std::fs::read_to_string(&path).map_err(|e| e.to_string())),
                        None => None,
                    };
                    Some((mtime, text))
                })
                .await;
            let Some((mtime, text)) = read else { return };
            let _ = this.update(cx, |ws, cx| {
                ws.keymap_mtime = mtime;
                let parsed = match text {
                    // Gone: back to the defaults.
                    None => Ok(Vec::new()),
                    Some(Ok(t)) => crate::keymap::parse(&t),
                    Some(Err(e)) => Err(e),
                };
                match parsed {
                    Ok(user) => {
                        let errors = crate::keymap::apply(cx, &user);
                        // macOS's menu bar shows the keys: they may have changed.
                        super::menu_bar::set_native(cx);
                        if let Some(first) = errors.first() {
                            let more = match errors.len() {
                                1 => String::new(),
                                n => format!(" (and {} more)", n - 1),
                            };
                            ws.toast(format!("keymap.json: {first}{more}."), true, None, cx);
                        }
                    }
                    Err(e) => ws.toast(
                        format!("keymap.json: {e}. Keeping the keys you had."),
                        true,
                        None,
                        cx,
                    ),
                }
            });
        })
        .detach();
    }

    /// Edit keymap.json: write one with instructions if there isn't one,
    /// then open it in the system's editor.
    pub(crate) fn edit_keymap(&mut self, cx: &mut Context<Self>) {
        let Some(path) = kitab_os::data_dir().map(|d| d.join("keymap.json")) else {
            return;
        };
        let template = crate::keymap::template(cx.all_action_names());
        cx.spawn(async move |this, cx| {
            let p = path.clone();
            let made = cx
                .background_spawn(async move {
                    if p.exists() {
                        return Ok(());
                    }
                    if let Some(dir) = p.parent() {
                        std::fs::create_dir_all(dir)?;
                    }
                    std::fs::write(&p, template)
                })
                .await;
            let _ = this.update(cx, |ws, cx| match made {
                Ok(()) => cx.open_with_system(&path),
                Err(e) => ws.toast(format!("Couldn't make keymap.json: {e}"), true, None, cx),
            });
        })
        .detach();
    }
}

/// Where a new backup is offered: Documents, else the home folder.
fn dirs_documents() -> std::path::PathBuf {
    let var = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    let home = std::env::var_os(var)
        .map(std::path::PathBuf::from)
        .unwrap_or_default();
    let docs = home.join("Documents");
    if docs.is_dir() { docs } else { home }
}
