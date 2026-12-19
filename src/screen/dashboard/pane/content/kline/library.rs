use super::{
    KlineChart,
    history::{Direction, History},
};
use data::{
    Pane,
    chart::kline::{SharedDrawing, drawing::DrawingId},
    stream::PersistStreamKind,
};
use exchange::Ticker;
use std::collections::BTreeMap;

#[derive(Default)]
pub struct DrawingLibrary {
    tickers: BTreeMap<Ticker, TickerDrawings>,
}

#[derive(Default)]
struct TickerDrawings {
    entries: Vec<SharedDrawing>,
    history: History<Vec<SharedDrawing>>,
    revision: u64,
    last_edit: u64,
    next_id: u64,
}

pub(super) enum DrawingChange {
    Edit {
        seq: u64,
        edits: Vec<SharedDrawingEdit>,
    },
    ClearRedo,
    Step(Direction),
}

pub(super) enum SharedDrawingEdit {
    Create(SharedDrawing),
    Update(SharedDrawing),
    Delete(DrawingId),
}

impl DrawingLibrary {
    pub(super) fn reserve_id(&mut self, ticker: Ticker) -> Option<DrawingId> {
        self.tickers.entry(ticker).or_default().reserve_id()
    }

    pub fn load(layouts: &mut data::Layouts) -> Self {
        let mut library = Self::default();
        for (ticker, entries) in std::mem::take(&mut layouts.shared_drawings) {
            let state = library.tickers.entry(ticker).or_default();
            state.entries = entries;
            state.bump_next_id();
        }
        for layout in &mut layouts.layouts {
            library.migrate(&mut layout.dashboard.pane);
            for (pane, _) in &mut layout.dashboard.popout {
                library.migrate(pane);
            }
        }
        library
    }

    fn migrate(&mut self, pane: &mut Pane) {
        match pane {
            Pane::Split { a, b, .. } => {
                self.migrate(a);
                self.migrate(b);
            }
            Pane::KlineChart {
                layout: Some(config),
                stream_type,
                ..
            } if !config.drawings.is_empty() => {
                let Some(&ticker) = stream_type.iter().find_map(|stream| match stream {
                    PersistStreamKind::Kline { ticker, .. }
                    | PersistStreamKind::Trades { ticker } => Some(ticker),
                    _ => None,
                }) else {
                    return;
                };
                let state = self.tickers.entry(ticker).or_default();
                let prior = state.entries.len();
                for mut drawing in std::mem::take(&mut config.drawings) {
                    if !drawing.object.is_shareable() {
                        config
                            .panel_drawings
                            .entry(ticker)
                            .or_default()
                            .push(drawing);
                        continue;
                    }
                    if state.entries[..prior].iter().any(|existing| {
                        let other = existing.entity();
                        other.object == drawing.object
                            && other.style == drawing.style
                            && other.locked == drawing.locked
                            && other.visible == drawing.visible
                    }) {
                        continue;
                    }
                    let Some(id) = state.reserve_id() else {
                        log::warn!("Shared drawing IDs exhausted for {ticker:?}");
                        continue;
                    };
                    drawing.id = id;
                    if let Ok(shared) = drawing.try_into() {
                        state.entries.push(shared);
                    }
                }
            }
            _ => {}
        }
    }

    pub fn saved(&self) -> BTreeMap<Ticker, Vec<SharedDrawing>> {
        self.tickers
            .iter()
            .filter(|(_, state)| !state.entries.is_empty())
            .map(|(&ticker, state)| (ticker, state.entries.clone()))
            .collect()
    }
}

impl TickerDrawings {
    fn reserve_id(&mut self) -> Option<DrawingId> {
        let next = self.next_id.checked_add(1)?;
        let id = DrawingId::shared(next);
        if id.local() != next {
            return None;
        }
        self.next_id = next;
        Some(id)
    }

    fn bump_next_id(&mut self) {
        let max_id = self
            .entries
            .iter()
            .map(|entry| entry.entity().id.local())
            .max()
            .unwrap_or(0);
        self.next_id = self.next_id.max(max_id);
    }

    fn apply(&mut self, seq: u64, edits: Vec<SharedDrawingEdit>) {
        let previous = self.entries.clone();
        for edit in edits {
            match edit {
                SharedDrawingEdit::Create(entry) => self.entries.push(entry),
                SharedDrawingEdit::Update(entry) => {
                    if let Some(existing) = self
                        .entries
                        .iter_mut()
                        .find(|old| old.entity().id == entry.entity().id)
                    {
                        *existing = entry;
                    }
                }
                SharedDrawingEdit::Delete(id) => {
                    self.entries.retain(|entry| entry.entity().id != id)
                }
            }
        }
        if previous != self.entries {
            self.history.record(seq, previous);
            self.last_edit = seq;
            self.revision += 1;
        }
    }
}

impl KlineChart {
    pub(crate) fn commit_drawings(&mut self, library: &mut DrawingLibrary) {
        if self.drawings.changes.is_empty() {
            return;
        }
        let ticker = self.base_ticker_info().ticker;
        let time = self.basis().is_time();
        let shared = library.tickers.entry(ticker).or_default();
        for change in std::mem::take(&mut self.drawings.changes) {
            match change {
                DrawingChange::Edit { seq, edits } => {
                    shared.apply(seq, edits);
                    self.drawings.revision = None;
                }
                DrawingChange::ClearRedo => shared.history.clear_redo(),
                DrawingChange::Step(direction) => {
                    let local = self.drawings.history.sequence(direction);
                    let global = time.then(|| shared.history.sequence(direction)).flatten();
                    let Some(seq) = direction.next(local, global) else {
                        continue;
                    };
                    if local == Some(seq) {
                        self.drawings.step(direction);
                        self.render_invalidation.invalidate();
                    }
                    if global == Some(seq) {
                        shared.history.step(direction, &mut shared.entries);
                        shared.revision += 1;
                    }
                }
            }
        }
    }

    pub(crate) fn sync_drawings(&mut self, library: &DrawingLibrary) {
        let Some(shared) = library.tickers.get(&self.base_ticker_info().ticker) else {
            return;
        };
        if self.drawings.revision == Some(shared.revision) || self.drawings.tools.is_dragging() {
            return;
        }
        if self.basis().is_time()
            && self
                .drawings
                .history
                .sequence(Direction::Redo)
                .is_some_and(|seq| seq < shared.last_edit)
        {
            self.drawings.history.clear_redo();
        }
        if self.drawings.tools.project_shared(&shared.entries) {
            self.render_invalidation.invalidate();
        }
        self.drawings.revision = Some(shared.revision);
    }

    pub(crate) fn park_drawings(&mut self, library: &mut DrawingLibrary) {
        self.drawings.finish_edit();
        self.commit_drawings(library);
    }
}
