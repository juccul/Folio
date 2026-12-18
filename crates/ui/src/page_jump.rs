//! Jumping through a document: typing a page number into the footer's page
//! counter, and the page sidebar's Sections view, which lists the outline
//! (chapters and sections) of the document's PDFs.
use super::*;

/// The footer's page counter while a page number is being typed into it.
pub(super) struct PageEntry {
    pub field: Entity<Field>,
    /// The field has had focus; losing it afterwards closes the entry.
    focused: bool,
    _subscriptions: [Subscription; 1],
}

/// One row of the Sections view.
#[derive(Clone)]
pub(super) struct Section {
    pub level: usize,
    pub title: String,
    pub asset: String,
    pub pdf_page: Option<u32>,
}

/// The outlines of the open document's PDFs, read off the UI thread.
#[derive(Default)]
pub(super) struct Sections {
    /// The PDF assets the outline was read for, in document order.
    assets: Vec<String>,
    pub loading: bool,
    pub rows: std::rc::Rc<Vec<Section>>,
    generation: u64,
}

/// The page number typed, as a page index within `total` pages: numbers
/// past either end go to the first or last page.
pub(super) fn typed_page(text: &str, total: usize) -> Option<usize> {
    let number = text.trim().parse::<u64>().ok()?;
    (total > 0).then(|| (number.max(1) as usize).min(total) - 1)
}

/// The PDF assets in `pages`, each once, in the order they first appear.
fn pdf_assets(pages: &[folio_document::Page]) -> Vec<String> {
    let mut assets: Vec<String> = Vec::new();
    for page in pages {
        if let Some(pdf) = &page.properties.pdf
            && !assets.contains(&pdf.asset)
        {
            assets.push(pdf.asset.clone());
        }
    }
    assets
}

impl NotesView {
    /// Turn the footer's page counter into a field for a page number.
    pub(super) fn open_page_entry(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let theme = Theme::new(&self.controller.settings);
        let current = self.controller.session().page + 1;
        let field = cx.new(|cx| {
            let mut field = Field::with_cx(current.to_string(), false, cx);
            field.theme = theme;
            field.compact = true;
            field.text_size = Some(13.);
            field.select_all_content();
            field.on_escape = Some(std::rc::Rc::new(|this: &mut NotesView, window, cx| {
                this.close_page_entry(window, cx)
            }));
            field
        });
        let submitted = cx.subscribe_in(&field, window, |this, field, _: &Submitted, window, cx| {
            let total = this.controller.session().document.pages.len();
            if let Some(index) = typed_page(&field.read(cx).content(), total) {
                this.go_to_page(index);
            }
            this.close_page_entry(window, cx);
        });
        field.read(cx).focus.focus(window);
        self.page_entry = Some(PageEntry {
            field,
            focused: false,
            _subscriptions: [submitted],
        });
        cx.notify();
    }

    pub(super) fn close_page_entry(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.page_entry.take().is_some() {
            self.focus.focus(window);
            cx.notify();
        }
    }

    /// Close the page entry once its field loses focus or the editor goes.
    pub(super) fn sync_page_entry(&mut self, window: &mut Window) {
        let library = self.library_open;
        let Some(entry) = &mut self.page_entry else {
            return;
        };
        let focused = entry.field.read(&()).focus.is_focused(window);
        if library || (entry.focused && !focused) {
            self.page_entry = None;
        } else {
            entry.focused |= focused;
        }
    }

    /// Whether the open document has PDF pages, whose outline the page
    /// sidebar can show.
    pub(super) fn has_pdf_pages(&self) -> bool {
        self.controller
            .session()
            .document
            .pages
            .iter()
            .any(|page| page.properties.pdf.is_some())
    }

    /// Read the outlines of the document's PDFs when they changed.
    fn sync_sections(&mut self, cx: &mut Context<Self>) {
        let assets = pdf_assets(&self.controller.session().document.pages);
        if assets == self.sections.assets {
            return;
        }
        self.sections.generation += 1;
        let generation = self.sections.generation;
        self.sections.assets = assets.clone();
        self.sections.rows = Default::default();
        self.sections.loading = !assets.is_empty();
        if assets.is_empty() {
            return;
        }
        let dir = self.controller.assets.clone();
        let task = cx.background_executor().spawn(async move {
            let mut rows = Vec::new();
            for asset in assets {
                // A PDF whose outline cannot be read lists no sections.
                for entry in folio_pdf::outline(&dir, &asset).unwrap_or_default() {
                    rows.push(Section {
                        level: entry.level,
                        title: entry.title,
                        asset: asset.clone(),
                        pdf_page: entry.page,
                    });
                }
            }
            rows
        });
        cx.spawn(async move |view, cx| {
            let rows = task.await;
            let _ = view.update(cx, |view, cx| {
                if view.sections.generation == generation {
                    view.sections.rows = std::rc::Rc::new(rows);
                    view.sections.loading = false;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// The document page each section opens: the first page showing its
    /// PDF page. Sections whose page was deleted have none.
    fn section_targets(&self, rows: &[Section]) -> Vec<Option<usize>> {
        let mut index = std::collections::HashMap::new();
        for (i, page) in self.controller.session().document.pages.iter().enumerate() {
            if let Some(pdf) = &page.properties.pdf {
                index.entry((pdf.asset.as_str(), pdf.page)).or_insert(i);
            }
        }
        rows.iter()
            .map(|row| index.get(&(row.asset.as_str(), row.pdf_page?)).copied())
            .collect()
    }

    /// The Sections view of the page sidebar: the PDF's outline, indented
    /// by level, with the section holding the current page marked.
    pub(super) fn sections_list(&mut self, cx: &mut Context<Self>) -> Div {
        self.sync_sections(cx);
        let theme = Theme::new(&self.controller.settings);
        let rows = self.sections.rows.clone();
        if rows.is_empty() {
            let message = if self.sections.loading {
                "Reading sections…"
            } else {
                "This PDF has no sections"
            };
            return div()
                .flex_1()
                .min_h_0()
                .p_4()
                .text_xs()
                .text_color(rgb(theme.muted))
                .child(message);
        }
        let targets = std::rc::Rc::new(self.section_targets(&rows));
        let current = self.controller.session().page;
        // The section you are in: the last one starting at or before the
        // current page.
        let active = targets
            .iter()
            .enumerate()
            .filter(|(_, target)| target.is_some_and(|t| t <= current))
            .max_by_key(|(i, target)| (target.unwrap_or(0), *i))
            .map(|(i, _)| i);
        let follow = (self.controller.active, active.unwrap_or(0));
        if !self.pages_shown.0 {
            // Shown afresh: centre the current section again.
            self.sections_followed = None;
        }
        if self.sections_followed != Some(follow) {
            self.sections_followed = Some(follow);
            self.sections_scroll.center_item(follow.1, false);
        }
        let total = rows.len();
        virtual_list(
            "section-list",
            total,
            30.,
            cx.processor(move |this, range: std::ops::Range<usize>, _, cx| {
                let theme = Theme::new(&this.controller.settings);
                let mut out = Vec::new();
                for i in range {
                    let row = &rows[i];
                    let target = targets[i];
                    let is_active = active == Some(i);
                    let title = if row.title.is_empty() { "Untitled".to_owned() } else { row.title.clone() };
                    let label = match target {
                        Some(page) => format!("Go to {title}, page {}", page + 1),
                        None => title.clone(),
                    };
                    let content = div()
                        .w_full()
                        .min_w_0()
                        .flex()
                        .items_center()
                        .gap_2()
                        .pl(px(row.level.min(6) as f32 * 12.))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_xs()
                                .font_weight(if row.level == 0 || is_active {
                                    FontWeight::MEDIUM
                                } else {
                                    FontWeight::NORMAL
                                })
                                .text_color(rgb(if target.is_none() {
                                    theme.muted
                                } else if is_active || row.level == 0 {
                                    theme.ink
                                } else {
                                    theme.secondary()
                                }))
                                .child(title),
                        )
                        .children(target.map(|page| {
                            div()
                                .flex_shrink_0()
                                .text_xs()
                                .text_color(rgb(theme.muted))
                                .child(format!("{}", page + 1))
                        }));
                    out.push(
                        div().h(px(30.)).px_2().flex().items_center().child(
                            this.control(
                                format!("section-{i}"),
                                label,
                                content.into_any_element(),
                                is_active,
                                cx,
                                move |this, _, _| {
                                    if let Some(page) = target {
                                        this.go_to_page(page);
                                    }
                                },
                            )
                            .w_full()
                            .px_2()
                            .py_1(),
                        ),
                    );
                }
                out
            }),
        )
        .track_scroll(ScrollHandle {
            rows: total,
            ..self.sections_scroll.clone()
        })
        .flex_1()
        .min_h_0()
        .py_1()
    }
}

#[cfg(test)]
mod tests {
    use super::typed_page;

    #[test]
    fn typed_page_numbers_clamp_to_the_document() {
        assert_eq!(typed_page("3", 10), Some(2));
        assert_eq!(typed_page(" 12 ", 10), Some(9));
        assert_eq!(typed_page("0", 10), Some(0));
        assert_eq!(typed_page("99999999999999999999", 10), None);
        assert_eq!(typed_page("x", 10), None);
        assert_eq!(typed_page("1", 0), None);
    }
}
