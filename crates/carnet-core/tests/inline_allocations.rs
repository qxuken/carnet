//! Allocation budgets for the questions asked on an editor keystroke.
use carnet_core::doc::{Block, Doc};
use carnet_core::inline;
use carnet_core::page::{self, Caret, Typing};
use std::hint::black_box;

#[path = "support/allocations.rs"]
mod allocations;
use allocations::REQUESTS;

fn requests<T>(f: impl FnOnce() -> T) -> usize {
    let before = REQUESTS.get();
    black_box(f());
    REQUESTS.get() - before
}

#[test]
fn absent_constructs_do_not_parse_the_paragraph() {
    let text = black_box("A **short note** with [a link](https://example.org) and café.");
    let _mode = inline::file_text();
    let n = requests(|| {
        assert!(inline::tiles(text).is_empty());
        assert!(inline::cell_pictures(text).is_empty());
        assert!(inline::breaks(text).is_empty());
        assert!(inline::dashes(text).is_empty());
    });
    assert_eq!(n, 0);
}

#[test]
fn only_the_breaks_allocate_when_typing_in_multiline_prose() {
    let mut text = "A **short note** with [a link](https://example.org) and café.\n".repeat(2_000);
    assert_eq!(requests(|| inline::breaks(black_box(&text))), 0);
    text.push_str("Next  \nline");
    assert_eq!(requests(|| inline::breaks(black_box(&text))), 1);
}

#[test]
fn plain_text_only_allocates_the_requested_result() {
    let text = black_box("A table cell with plain words and Кириллица");
    assert_eq!(requests(|| inline::styles(text)), 1);
    assert_eq!(requests(|| inline::plain(text)), 1);
    assert_eq!(requests(|| inline::runs(text)), 1);
    assert_eq!(requests(|| inline::Visible::of(text)), 1);
}

#[test]
fn toolbar_style_uses_a_single_parse_of_the_caret_paragraph() {
    let text = "A **short note** and [a link](https://example.org) then *more*";
    let doc = Doc::new(vec![Block::text(text)]);
    let caret = Caret::at(page::last(&doc));
    let typing = Typing::default();
    assert!(typing.style_at(&doc, caret).italic);
    let _mode = inline::file_text();
    let once = requests(|| inline::styles(black_box(text)));
    let toolbar = requests(|| typing.style_at(black_box(&doc), caret));
    assert!(toolbar <= once, "toolbar {toolbar}, one parse {once}");
}
