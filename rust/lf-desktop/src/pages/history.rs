//! History: search (debounced, background), continuous paging, detail pane,
//! copy final/original, delete and clear with confirmation.

use std::time::Duration;

use gpui::{
    div, prelude::*, px, ClipboardItem, Context, Entity, FocusHandle, FontWeight, KeyDownEvent,
    ScrollHandle, Window,
};
use lf_core::history::HistoryEntry;
use lf_ui::hub_model;

use crate::app::{Confirm, PageCx};
use crate::controllers::history::{self, Loaded};
use crate::controllers::retry::{self, RetryKey};
use crate::page::Page;
use crate::pages::{header, page, split};
use crate::theme::{size, space, theme, Tone};
use crate::ui::input::{InputEvent, TextInput};
use crate::ui::{self, Button};

pub struct HistoryPage {
    pcx: PageCx,
    search: Entity<TextInput>,
    /// Backend pages and the detail-only cited entry.
    list: history::Listing,
    loading: bool,
    /// The last dispatched read (in flight while `loading`).
    reading: history::Read,
    /// The query `list` holds results for (the search box may be ahead).
    listed_query: String,
    error: Option<String>,
    selected: Option<i64>,
    pending_select: Option<i64>,
    generation: u64,
    debounce: u64,
    show_original: bool,
    list_focus: FocusHandle,
    scroll: ScrollHandle,
    total: Option<i64>,
    /// The last retry result this page has applied (`Finished::seq`).
    retry_seen: u64,
    /// A poll of the shared retry slot is scheduled.
    retry_watch: bool,
}

impl HistoryPage {
    pub fn new(pcx: PageCx, cx: &mut Context<Self>) -> Self {
        let search =
            cx.new(|cx| TextInput::new(cx, "Search your dictations").label("Search history"));
        cx.subscribe(&search, |this, _, event, cx| match event {
            InputEvent::Changed => this.schedule_search(cx),
            InputEvent::Submit => this.load(0, cx),
        })
        .detach();
        let mut page = HistoryPage {
            pcx,
            search,
            list: history::Listing::default(),
            loading: true,
            reading: history::Read::page(0),
            listed_query: String::new(),
            error: None,
            selected: None,
            pending_select: None,
            generation: 0,
            debounce: 0,
            show_original: false,
            list_focus: cx.focus_handle().tab_stop(true),
            scroll: ScrollHandle::new(),
            total: None,
            retry_seen: 0,
            retry_watch: false,
        };
        // A result that finished while no History page existed is already in
        // the store (this load reads it); only later results are applied.
        let jobs = page.pcx.services.retry_jobs.clone();
        page.retry_seen = jobs.last().map_or(0, |f| f.seq);
        if jobs.running().is_some() {
            page.watch_retry(cx);
        }
        page.load(0, cx);
        page
    }

    /// Retry `key` (no-op while any retry runs, including this one).
    pub(crate) fn start_retry(&mut self, key: RetryKey, cx: &mut Context<Self>) {
        let services = &self.pcx.services;
        if services.retry_jobs.start(
            services.root.clone(),
            services.config(),
            key,
            services.retry.clone(),
        ) {
            self.watch_retry(cx);
        }
        cx.notify();
    }

    /// Poll the shared slot until the running job finishes. The worker
    /// commits on its own; this only shows the result.
    fn watch_retry(&mut self, cx: &mut Context<Self>) {
        if self.retry_watch {
            return;
        }
        self.retry_watch = true;
        cx.spawn(async move |this, cx| loop {
            cx.background_executor()
                .timer(Duration::from_millis(150))
                .await;
            let again = this
                .update(cx, |this, cx| this.poll_retry(cx))
                .unwrap_or(false);
            if !again {
                break;
            }
        })
        .detach();
    }

    /// Apply a newly finished retry; `true` while one is still running.
    fn poll_retry(&mut self, cx: &mut Context<Self>) -> bool {
        let jobs = self.pcx.services.retry_jobs.clone();
        let before = self.retry_seen;
        let observed = jobs.observe(&mut self.retry_seen);
        if observed.missed {
            self.load(0, cx);
        }
        if !observed.updated.is_empty() {
            for entry in observed.updated {
                // In place: same position, cursor, selection and citation.
                self.list.replace(entry);
            }
            // A search may have gained or lost the row: refresh the loaded
            // prefix from the store, keeping progress and the selection.
            let in_flight = self.loading.then_some(self.reading);
            if let Some(read) =
                history::after_retry(&self.listed_query, self.list.next_offset(), in_flight)
            {
                let query = self.listed_query.clone();
                self.dispatch(read, query, cx);
            }
            self.pcx.toast(
                if self.pcx.services.retry.simulated() {
                    "Simulated transcription saved (no speech model ran)"
                } else {
                    "Transcription updated"
                },
                cx,
            );
        }
        if self.retry_seen != before {
            self.recount();
            cx.notify();
        }
        // From the same snapshot as the results: a job that finishes right
        // after this observation is still seen as running, so we poll again.
        let running = observed.running;
        if !running {
            self.retry_watch = false;
        }
        running
    }

    /// Read the count again after this window changed the store.
    fn recount(&mut self) {
        self.total = history::total(&self.pcx.services.root).ok();
    }

    /// The line under the heading (none until the first load).
    pub(crate) fn count_line(&self) -> Option<String> {
        self.total.map(history::count_line)
    }

    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        self.load(0, cx);
    }

    fn query(&self, cx: &Context<Self>) -> String {
        self.search.read(cx).text().to_string()
    }

    fn schedule_search(&mut self, cx: &mut Context<Self>) {
        self.debounce += 1;
        let ticket = self.debounce;
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(200))
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.debounce == ticket {
                    this.load(0, cx);
                }
            });
        })
        .detach();
    }

    /// Load from `offset` (0 replaces the list; otherwise appends).
    fn load(&mut self, offset: i64, cx: &mut Context<Self>) {
        let query = self.query(cx);
        self.dispatch(history::Read::page(offset), query, cx);
    }

    /// One fenced read of `query` (see [`history::ReadTicket`]).
    fn dispatch(&mut self, read: history::Read, query: String, cx: &mut Context<Self>) {
        self.generation += 1;
        let ticket = history::ReadTicket {
            generation: self.generation,
            retry_seq: self.pcx.services.retry_jobs.seq(),
        };
        let root = self.pcx.services.root.clone();
        self.loading = true;
        self.reading = read;
        cx.spawn(async move |this, cx| {
            let q = query.clone();
            let result = cx
                .background_executor()
                .spawn(async move {
                    history::read(&root, ticket.generation, &q, read, read.offset == 0)
                })
                .await;
            let _ = this.update(cx, |this, cx| this.loaded(ticket, read, query, result, cx));
        })
        .detach();
        cx.notify();
    }

    fn loaded(
        &mut self,
        ticket: history::ReadTicket,
        read: history::Read,
        query: String,
        result: anyhow::Result<Loaded>,
        cx: &mut Context<Self>,
    ) {
        // Judged before the result is looked at, so an obsolete request's
        // error is dropped too, and a read that crossed a retry commit is
        // repeated (same query and intent; see `Read::again`).
        match ticket.judge(self.generation, self.pcx.services.retry_jobs.seq()) {
            history::Delivery::Obsolete => return,
            history::Delivery::Reread => {
                let again = read.again(&query);
                return self.dispatch(again, query, cx);
            }
            history::Delivery::Apply => {}
        }
        let Ok(loaded) = result else {
            if let Err(err) = result {
                self.error = Some(format!("Couldn't read your history: {err:#}"));
            }
            self.loading = false;
            cx.notify();
            return;
        };
        if loaded.generation != self.generation {
            return; // stale
        }
        self.loading = false;
        self.error = None;
        if let Some(stats) = &loaded.stats {
            self.total = Some(stats.total_dictations);
        }
        self.listed_query = loaded.query.clone();
        if read.keep_selection {
            // The selection as of now (it may have changed during the read).
            self.list.refresh(loaded, self.selected);
        } else {
            self.list.apply(loaded);
        }
        if let Some(id) = self.pending_select.take() {
            if self.list.in_pages(id) {
                self.selected = Some(id);
            } else if let Ok(Some(entry)) = self.pcx.services.history().and_then(|h| h.get(id)) {
                // Detail only: the page cursor is untouched.
                self.list.cite(entry);
                self.selected = Some(id);
            }
        }
        if self.selected.is_some_and(|id| self.list.find(id).is_none()) {
            self.selected = None;
        }
        cx.notify();
    }

    pub fn select_id(&mut self, id: i64, cx: &mut Context<Self>) {
        if self.list.find(id).is_some() {
            self.selected = Some(id);
            self.show_original = false;
            cx.notify();
        } else {
            self.pending_select = Some(id);
            self.load(0, cx);
        }
    }

    /// The list's focus handle (what a row click focuses), for shell tests.
    #[cfg(test)]
    pub(crate) fn list_focus(&self) -> FocusHandle {
        self.list_focus.clone()
    }

    /// The listed rows, for shell tests.
    #[cfg(test)]
    pub(crate) fn rows(&self) -> Vec<HistoryEntry> {
        self.list.entries.clone()
    }

    pub fn focus_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.search.read(cx).focus(window);
    }

    pub fn clear_search(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        if !self.search.read(cx).is_empty() {
            self.search.update(cx, |s, cx| s.set_text("", cx));
            self.load(0, cx);
        }
    }

    fn retry_view(&self, entry: &HistoryEntry) -> retry::RetryView {
        let services = &self.pcx.services;
        retry::view(entry, services.retry.as_ref(), &services.retry_jobs)
    }

    fn selected_entry(&self) -> Option<&HistoryEntry> {
        self.selected.and_then(|id| self.list.find(id))
    }

    fn copy(&self, text: String, what: &str, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        self.pcx.toast(format!("Copied {what}"), cx);
    }

    fn ask_delete(&mut self, id: i64, cx: &mut Context<Self>) {
        // The row as shown now: once it is deleted elsewhere, a newer
        // dictation can reuse its id.
        let ts = self.list.find(id).map(|e| e.ts);
        let this = cx.entity().downgrade();
        self.pcx.confirm(
            Confirm {
                title: "Delete this dictation?".into(),
                body: "It's removed from your history on this device. This can't be undone.".into(),
                verb: "Delete".into(),
                destructive: true,
                on_confirm: std::rc::Rc::new(move |_, cx| {
                    let _ = this.update(cx, |p, cx| p.delete_loaded(id, ts, cx));
                }),
            },
            cx,
        );
    }

    /// Delete `id` as the list shows it now, for shell tests.
    #[cfg(test)]
    pub(crate) fn delete(&mut self, id: i64, cx: &mut Context<Self>) {
        let ts = self.list.find(id).map(|e| e.ts);
        self.delete_loaded(id, ts, cx);
    }

    /// Delete the row loaded as `(id, ts)`. A row that is gone, or whose id
    /// now names a newer dictation, deletes nothing: the list is reloaded.
    fn delete_loaded(&mut self, id: i64, ts: Option<f64>, cx: &mut Context<Self>) {
        let result = match ts {
            Some(ts) => history::delete_exact(&self.pcx.services.root, id, ts),
            None => Ok(false),
        };
        match result {
            Ok(true) => {
                let index = self.list.remove(id);
                self.selected = index
                    .and_then(|i| {
                        self.list
                            .entries
                            .get(i.min(self.list.entries.len().saturating_sub(1)))
                    })
                    .map(|e| e.id);
                self.recount();
                self.pcx.toast("Dictation deleted", cx);
            }
            Ok(false) => {
                self.pcx
                    .toast("That dictation changed; history refreshed", cx);
                self.refresh(cx);
            }
            Err(err) => self.pcx.toast(format!("Couldn't delete: {err:#}"), cx),
        }
        cx.notify();
    }

    fn ask_clear(&mut self, cx: &mut Context<Self>) {
        let this = cx.entity().downgrade();
        self.pcx.confirm(
            Confirm {
                title: "Clear all history?".into(),
                body: format!(
                    "{} Every dictation and stored audio clip on this device is deleted. This can't be undone.",
                    hub_model::HISTORY_CLEAR_CONFIRM
                )
                .into(),
                verb: "Clear history".into(),
                destructive: true,
                on_confirm: std::rc::Rc::new(move |_, cx| {
                    let _ = this.update(cx, |p, cx| {
                        match history::clear(&p.pcx.services.root) {
                            Ok(n) => p.pcx.toast(format!("Cleared {n} dictations"), cx),
                            Err(err) => p.pcx.toast(format!("Couldn't clear history: {err:#}"), cx),
                        }
                        p.selected = None;
                        p.load(0, cx);
                    });
                }),
            },
            cx,
        );
    }

    fn on_list_key(&mut self, event: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        let ks = &event.keystroke;
        let index = self
            .selected
            .and_then(|id| self.list.entries.iter().position(|e| e.id == id));
        let n = self.list.entries.len();
        if n == 0 {
            return;
        }
        let next = match ks.key.as_str() {
            "down" => Some(index.map_or(0, |i| (i + 1).min(n - 1))),
            "up" => Some(index.map_or(0, |i| i.saturating_sub(1))),
            "home" => Some(0),
            "end" => Some(n - 1),
            "pagedown" => Some(index.map_or(0, |i| (i + 10).min(n - 1))),
            "pageup" => Some(index.map_or(0, |i| i.saturating_sub(10))),
            "delete" => {
                if let Some(id) = self.selected {
                    self.ask_delete(id, cx);
                }
                None
            }
            "c" if ks.modifiers.secondary() => {
                if let Some(e) = self.selected_entry() {
                    self.copy(e.final_text.clone(), "text", cx);
                }
                None
            }
            _ => return,
        };
        if let Some(i) = next {
            self.selected = Some(self.list.entries[i].id);
            self.show_original = false;
            if i + 1 >= n && self.list.more && !self.loading {
                let offset = self.list.next_offset();
                self.load(offset, cx);
            }
            cx.notify();
        }
        cx.stop_propagation();
    }

    fn render_list(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = theme(cx).clone();
        let now = history::now();
        let searching = !self.search.read(cx).is_empty();
        let focused = self.list_focus.is_focused(window);
        let mut rows = div().flex().flex_col().w_full().min_w_0();
        if self.list.entries.is_empty() && !self.loading {
            let (h, d, button, _) = hub_model::history_empty_state(searching, false);
            let action = if searching {
                Some(
                    Button::new("clear-search", button)
                        .on_click(cx.listener(|this, _, w, cx| this.clear_search(w, cx)))
                        .into_any_element(),
                )
            } else {
                let pcx = self.pcx.clone();
                Some(
                    Button::new("history-empty-home", "Setup steps")
                        .on_click(move |_, _, cx| pcx.navigate(Page::Home, None, cx))
                        .into_any_element(),
                )
            };
            rows = rows.child(ui::empty_state(&t, "history", h, d, action));
        }
        let mut last_day = String::new();
        for entry in &self.list.entries {
            let day = history::day_label(entry.ts, now);
            if day != last_day {
                rows = rows.child(
                    ui::supporting(&t, day.clone())
                        .font_weight(FontWeight::MEDIUM)
                        .px(space::s6())
                        .pt(space::s6())
                        .pb(space::s2()),
                );
                last_day = day;
            }
            let id = entry.id;
            let selected = self.selected == Some(id);
            let chip = hub_model::history_status_chip(&entry.status);
            rows = rows.child(
                div()
                    .id(("history-row", id as u64))
                    .relative()
                    .flex()
                    .flex_col()
                    .w_full()
                    .min_w_0()
                    .gap(space::s1())
                    .px(space::s6())
                    .py(space::s4())
                    .cursor_pointer()
                    .border_b_1()
                    .border_color(t.border)
                    .when(selected, |d| d.bg(t.selected))
                    .when(!selected, |d| d.hover(|s| s.bg(t.hover)))
                    .when(selected, |d| {
                        d.child(
                            div()
                                .absolute()
                                .left(px(0.))
                                .top(px(0.))
                                .bottom(px(0.))
                                .w(px(2.))
                                .bg(t.accent),
                        )
                    })
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.selected = Some(id);
                        this.show_original = false;
                        window.focus(&this.list_focus);
                        cx.notify();
                    }))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .w_full()
                            .min_w_0()
                            .gap(space::s4())
                            .child(
                                // No `whitespace_nowrap`: GPUI then skips the
                                // truncating re-measure and clips mid-letter.
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .line_clamp(1)
                                    .text_ellipsis()
                                    .when(selected, |d| d.font_weight(FontWeight::MEDIUM))
                                    .child(history::row_preview(entry)),
                            )
                            .when_some(chip, |d, (label, failed)| {
                                d.child(div().flex_none().child(ui::token(
                                    &t,
                                    if failed { Tone::Error } else { Tone::Neutral },
                                    label,
                                )))
                            }),
                    )
                    .child(
                        ui::supporting(
                            &t,
                            format!(
                                "{}  ·  {}",
                                history::time_label(entry.ts),
                                entry
                                    .app_name
                                    .clone()
                                    .filter(|a| !a.is_empty())
                                    .unwrap_or_else(|| "Unknown app".into())
                            ),
                        )
                        .min_w_0()
                        .overflow_hidden()
                        .line_clamp(1)
                        .text_ellipsis(),
                    ),
            );
        }
        if self.list.more {
            let offset = self.list.next_offset();
            rows = rows.child(
                div().p(space::s6()).child(
                    Button::new("load-more", "Load more")
                        .busy(self.loading)
                        .on_click(cx.listener(move |this, _, _, cx| this.load(offset, cx))),
                ),
            );
        }
        let ring = ui::ring(&t);
        div()
            .flex()
            .flex_col()
            .size_full()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(space::s4())
                    .p(space::s6())
                    .child(ui::icon("search", t.icon_secondary))
                    .child(self.search.clone()),
            )
            .when_some(self.error.clone(), |d, e| {
                d.child(
                    div()
                        .px(space::s6())
                        .child(ui::banner(&t, Tone::Error, e, None)),
                )
            })
            .child(
                div()
                    .id("history-list")
                    .track_focus(&self.list_focus)
                    .track_scroll(&self.scroll)
                    .on_key_down(cx.listener(Self::on_list_key))
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .bg(t.bg_surface)
                    .when(focused, move |d| d.shadow(ring.clone()))
                    .child(rows),
            )
    }

    fn render_detail(&self, narrow: bool, cx: &mut Context<Self>) -> impl IntoElement {
        let t = theme(cx).clone();
        let Some(entry) = self.selected_entry().cloned() else {
            return div()
                .id("history-detail")
                .size_full()
                .child(ui::empty_state(
                    &t,
                    "file-text",
                    "Select a dictation to read it",
                    "Use the list, or the arrow keys once it's focused.",
                    None,
                ));
        };
        let now = history::now();
        let distinct = history::has_distinct_original(&entry);
        let final_text = entry.final_text.clone();
        let raw = entry.raw_text.clone();
        let id = entry.id;
        let has_audio = entry.audio_path.as_deref().is_some_and(|p| !p.is_empty());
        let can_retry = hub_model::history_row_actions(&entry.kind, has_audio)
            .iter()
            .any(|(name, _)| *name == "Retry");
        let mut actions = div()
            .debug_selector(|| "history-actions".into())
            .flex()
            .flex_wrap()
            .gap(space::s4());
        actions = actions.child(
            Button::new("copy-final", "Copy")
                .primary()
                .icon("copy")
                .disabled(final_text.is_empty())
                .on_click(
                    cx.listener(move |this, _, _, cx| this.copy(final_text.clone(), "text", cx)),
                ),
        );
        if distinct {
            let raw = raw.clone();
            actions = actions.child(
                Button::new("copy-raw", "Copy original")
                    .icon("copy")
                    .on_click(
                        cx.listener(move |this, _, _, cx| this.copy(raw.clone(), "original", cx)),
                    ),
            );
        }
        let retry_view = can_retry.then(|| self.retry_view(&entry));
        if let Some(view) = &retry_view {
            let key = RetryKey::of(&entry);
            // Secondary to Copy. While this row is retrying the button stays
            // enabled and focusable (Button::busy would drop focus); a repeat
            // activation is refused by the shared slot.
            let mut button = Button::new("retry", if view.mine { "Retrying…" } else { "Retry" })
                .icon(if view.mine {
                    "loader-circle"
                } else {
                    "rotate-ccw"
                });
            button = match (&view.blocked, view.mine) {
                (Some(reason), _) => button.disabled(true).tooltip(reason.clone()),
                (None, true) => button.tooltip("Transcribing the saved audio again…"),
                (None, false) => {
                    button.on_click(cx.listener(move |this, _, _, cx| this.start_retry(key, cx)))
                }
            };
            actions = actions.child(button);
        }
        actions = actions.child(
            Button::new("delete-entry", "Delete")
                .ghost()
                .icon("trash-2")
                .on_click(cx.listener(move |this, _, _, cx| this.ask_delete(id, cx))),
        );
        let text_body = if entry.final_text.is_empty() && entry.raw_text.is_empty() {
            ui::secondary(
                &t,
                match entry.status.as_str() {
                    "failed" => "This dictation failed, so there's no text.",
                    _ => "Nothing was heard in this recording.",
                },
            )
        } else {
            ui::reading(&t, history::row_text(&entry))
        };
        div()
            .id("history-detail")
            .debug_selector(|| "history-detail".into())
            .size_full()
            .min_w_0()
            .overflow_y_scroll()
            .child(
                div()
                    .debug_selector(|| "history-detail-column".into())
                    .flex()
                    .flex_col()
                    .gap(space::s6())
                    .p(space::s10())
                    .w_full()
                    .min_w_0()
                    .max_w(px(size::READING + 64.))
                    .when(narrow, |d| {
                        d.child(
                            Button::new("history-back", "Back to list")
                                .ghost()
                                .icon("arrow-left")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.selected = None;
                                    cx.notify();
                                })),
                        )
                    })
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(space::s1())
                            .child(ui::label(
                                &t,
                                hub_model::history_when(entry.ts)
                                    .format("%A, %B %-d · %-I:%M %p")
                                    .to_string(),
                            ))
                            .child(ui::supporting(
                                &t,
                                format!(
                                    "{}  ·  {:.0} s  ·  {} words",
                                    hub_model::history_meta_line(
                                        entry.app_name.as_deref(),
                                        entry.ts,
                                        &entry.kind,
                                        now
                                    ),
                                    entry.duration_s,
                                    entry.words
                                ),
                            )),
                    )
                    .child(text_body)
                    .when_some(
                        retry_view.as_ref().and_then(|v| v.error.clone()),
                        |d, message| {
                            let key = RetryKey::of(&entry);
                            d.child(
                                ui::banner(
                                    &t,
                                    Tone::Error,
                                    format!("Retry failed. {message}"),
                                    Some(
                                        Button::new("retry-again", "Try again")
                                            .small()
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.start_retry(key, cx)
                                            }))
                                            .into_any_element(),
                                    ),
                                )
                                .debug_selector(|| "history-retry-banner".into()),
                            )
                        },
                    )
                    .child(actions)
                    .when_some(retry_view.map(|v| v.note), |d, note| {
                        d.child(
                            ui::supporting(&t, note).debug_selector(|| "history-retry-note".into()),
                        )
                    })
                    .when(distinct, |d| {
                        let open = self.show_original;
                        d.child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(space::s4())
                                .pt(space::s4())
                                .child(
                                    Button::new(
                                        "toggle-original",
                                        if open {
                                            "Hide original"
                                        } else {
                                            "Show original"
                                        },
                                    )
                                    .ghost()
                                    .small()
                                    .icon(if open {
                                        "chevron-down"
                                    } else {
                                        "chevron-right"
                                    })
                                    .on_click(cx.listener(
                                        |this, _, _, cx| {
                                            this.show_original = !this.show_original;
                                            cx.notify();
                                        },
                                    )),
                                )
                                .when(open, |d| {
                                    d.child(
                                        div()
                                            .p(space::s6())
                                            .rounded(size::radius_element())
                                            .bg(t.bg_muted)
                                            .child(ui::reading(&t, raw.clone())),
                                    )
                                }),
                        )
                    }),
            )
    }
}

impl Render for HistoryPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = theme(cx).clone();
        let narrow = window.viewport_size().width < px(1100.);
        let clear = Button::new("clear-all", "Clear all…")
            .ghost()
            .icon("trash-2")
            .disabled(self.list.entries.is_empty() && self.search.read(cx).is_empty())
            .on_click(cx.listener(|this, _, _, cx| this.ask_clear(cx)))
            .into_any_element();
        let support = self.count_line().map(Into::into);
        let history_off = !self
            .pcx
            .services
            .config()
            .field_bool("history_enabled")
            .unwrap_or(true);
        let banner = history_off.then(|| {
            let pcx = self.pcx.clone();
            div().px(space::s10()).pt(space::s5()).child(ui::banner(
                &t,
                Tone::Info,
                "History is off. New dictations aren't being saved.",
                Some(
                    Button::new("history-off-settings", "Privacy settings")
                        .small()
                        .on_click(move |_, _, cx| pcx.navigate(Page::Settings, Some("privacy"), cx))
                        .into_any_element(),
                ),
            ))
        });
        let body = if narrow && self.selected.is_some() {
            div()
                .flex()
                .flex_1()
                .min_h_0()
                .min_w_0()
                .child(self.render_detail(true, cx))
        } else if narrow {
            div()
                .flex()
                .flex_col()
                .flex_1()
                .min_h_0()
                .child(self.render_list(window, cx))
        } else {
            let list = self.render_list(window, cx);
            let detail = self.render_detail(false, cx);
            split(&t, list, detail)
        };
        page(
            header(&t, "History", support, vec![clear]),
            div()
                .flex()
                .flex_col()
                .size_full()
                .children(banner)
                .child(body),
        )
    }
}
