//! The editor asks these questions repeatedly while drawing the toolbar.
use carnet_core::doc::{Block, Doc, Kind, Table};
use carnet_core::page::{self, Caret, Pos, Slot};
use std::hint::black_box;

#[path = "support/allocations.rs"]
mod allocations;
use allocations::REQUESTS;

#[test]
fn warm_caret_queries_do_not_allocate_even_across_large_tables() {
    let doc = Doc::new(vec![
        Block::text("abc"),
        Block::new(Kind::Table(Table::new(64, 128))),
        Block::text("déf"),
    ]);
    // Warm the document's lazy block index outside the measurement.
    let anchor = page::last(&doc);
    let head = page::start(*page::block_slots(&doc.blocks()[1]).last().unwrap());
    let before = REQUESTS.get();
    for c in [Caret::at(anchor), Caret::at(head), Caret { anchor, head }] {
        let c = black_box(c);
        black_box(page::ordered(&doc, c));
        black_box(page::touched(&doc, c));
        black_box(page::contains(&doc, c, head));
        black_box(page::fix(&doc, c));
        black_box(page::first(&doc));
        black_box(page::last(&doc));
    }
    assert_eq!(REQUESTS.get() - before, 0);
}

#[test]
fn indexed_positions_agree_with_reading_order_including_stale_endpoints() {
    let mut table = Table::new(2, 2);
    table.insert_row(0);
    table.insert_col(0);
    let block = Block::new(Kind::Table(table.clone()));
    let id = block.id;
    let doc = Doc::new(vec![Block::text("éx"), block, Block::text("end")]);
    let first = Slot::block(doc.blocks()[0].id);
    let mut expected = vec![first];
    for row in &table.rows {
        for &col in &table.cols {
            expected.push(Slot { block: id, cell: Some((row.id, col)) });
        }
    }
    expected.push(Slot::block(doc.blocks()[2].id));
    assert_eq!(page::slots(&doc), expected);
    let mut endpoints = expected.clone();
    for stale in [
        Slot::block(0),
        Slot::block(id),
        Slot { block: id, cell: Some((0, table.cols[0])) },
        Slot { block: id, cell: Some((table.rows[0].id, 0)) },
        Slot { block: first.block, cell: expected[1].cell },
    ] {
        let caret = Caret::at(Pos { slot: stale, byte: 1 });
        assert_eq!(page::fix(&doc, caret), Caret::at(page::start(first)));
        endpoints.push(stale);
    }
    let index = |s| expected.iter().position(|&x| x == s).unwrap_or(0);
    for &a in &endpoints {
        for &b in &endpoints {
            let anchor = Pos { slot: a, byte: 2 };
            let head = page::start(b);
            let reversed = (index(a), anchor.byte) > (index(b), head.byte);
            let ordered = if reversed { (head, anchor) } else { (anchor, head) };
            assert_eq!(page::ordered(&doc, Caret { anchor, head }), ordered);
            assert_eq!(page::before(&doc, head, anchor), reversed);
        }
    }
    for (i, &s) in expected.iter().enumerate() {
        let p = page::start(s);
        assert_eq!(page::fix(&doc, Caret::at(p)), Caret::at(p));
        if i > 0 {
            let prev = page::end(&doc, expected[i - 1]);
            assert_eq!(page::left(&doc, Caret::at(p), false, true).head, prev);
            assert_eq!(page::right(&doc, Caret::at(prev), false, true).head, p);
        }
    }
}

#[test]
fn coverage_is_limited_to_the_selected_cells_in_either_direction() {
    let doc = Doc::new(vec![
        Block::text("above"),
        Block::new(Kind::Table(Table::new(3, 3))),
        Block::new(Kind::Divider),
        Block::text("below"),
    ]);
    let slots = page::slots(&doc);
    let table = doc.blocks()[1].id;
    let divider = doc.blocks()[2].id;
    for (i, &first) in slots.iter().enumerate() {
        for (j, &last) in slots.iter().enumerate().skip(i) {
            let a = page::start(first);
            let b = page::end(&doc, last);
            if a == b {
                continue;
            }
            for (anchor, head) in [(a, b), (b, a)] {
                let cov = page::coverage(&doc, Caret { anchor, head });
                assert_eq!(cov.parts.len(), j - i + 1);
                for s in &slots[i..=j] {
                    assert_eq!(cov.parts[s], (0, page::len(&doc, *s)));
                }
                assert_eq!(cov.whole.contains(&table), i <= 1 && j >= 9);
                assert_eq!(cov.whole.contains(&divider), i <= 10 && j >= 10);
            }
        }
    }
}
