// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! A read that returns only the Markdown does not build the structured rows.
//! Its answer has to be the one it gave when it built them and dropped them.

use super::*;
use crate::{
    element_query::{filter_rows_with_indices, Query, MAX_OBSERVATIONS},
    walk_budget::WalkStop,
    window_state_view,
};

#[derive(Clone)]
struct Row {
    index: Option<usize>,
    role: &'static str,
    text: String,
}

impl Row {
    fn node(&self) -> Node<'_> {
        let text = Some(self.text.as_str());
        Node {
            index: self.index,
            role: self.role,
            depth: 1,
            name: text.filter(|_| self.index.is_some()),
            label: text,
            value: text.filter(|_| self.index.is_none()),
            frame: Some(Frame::Pixels(12, 22, 4, 2)),
            ..Default::default()
        }
    }
}

/// Buttons and display rows in turn, then `extra`.
fn tree(rows: usize, extra: &[(bool, &'static str, String)]) -> Vec<Row> {
    let plain = (0..rows).map(|n| (n % 2 == 0, ["button", "label"][n % 2], format!("Row {n}")));
    let mut next = 0;
    plain
        .chain(extra.iter().cloned())
        .map(|(indexed, role, text)| {
            let index = indexed.then_some(next);
            next += usize::from(indexed);
            Row { index, role, text }
        })
        .collect()
}

fn read(
    platform: Platform,
    rows: &[Row],
    id: u32,
    query: Option<&str>,
    args: &Value,
    observation_only: bool,
) -> WindowObservation {
    let lines: Vec<_> = rows
        .iter()
        .map(|row| (1, row.node().text(platform)))
        .collect();
    let text = match query {
        Some(query) => {
            let result = filter_rows_with_indices(&lines, &Query::parse(query), 5000);
            TreeText::filtered_with_indices(result.text, result.visible)
        }
        None => TreeText::of(&lines),
    };
    WindowObservation {
        window: WINDOW,
        platform,
        walked: Some(Walked {
            tree: RawTree {
                nodes: TreeRows::new(rows.to_vec(), Row::node, |_| None),
                snapshot: None,
                text,
                walk: WalkOutcome {
                    stop: Some(WalkStop::NodeBudget),
                    ..WalkOutcome::timed_out(1000, Duration::ZERO)
                },
                complete: false,
                page_pending: false,
                source: source(platform),
            },
            bound: true,
            shortfall: None,
            unanswered: None,
        }),
        image: None,
        facts: None,
        background: None,
        timings: Timings {
            started: Instant::now(),
            preflight: Duration::ZERO,
            revalidation: Duration::ZERO,
            launch_wait: Duration::ZERO,
            walk: Duration::ZERO,
            capture: Duration::ZERO,
        },
        attempts: None,
        encode: Duration::ZERO,
        view: WindowView {
            options: ViewOptions::from_args(args).ok().unwrap(),
            key: ViewKey {
                query: query.map(str::to_owned),
                max_elements: 5000,
                max_depth: None,
            },
            observation_only,
            display_only: false,
        },
        update: SnapshotUpdate {
            id: Some(id),
            ..Default::default()
        },
        failure: None,
    }
}

/// The answer as before: every row built, then shaped by the view.
fn answer_from_every_row(
    store: &Observations<Payload>,
    platform: Platform,
    rows: &[Row],
    query: Option<&str>,
    args: &Value,
) -> ToolResult {
    let raw = read(platform, rows, 2, query, args, true);
    let key = raw.view.key.clone();
    let mut answer = wire::observe::window_response(raw, store);
    let structured = answer.structured_content.as_mut().unwrap();
    let built = structured["elements"].as_array().unwrap().len();
    assert_eq!(structured["returned_element_count"], built);
    window_state_view::apply(
        store,
        &ViewOptions::from_args(args).ok().unwrap(),
        &window_state_view::ViewContext {
            pid: 4,
            window_id: 9,
            key,
            focus_probe: None,
        },
        &mut answer.content,
        structured,
    );
    answer
}

#[test]
fn a_markdown_read_answers_as_if_it_had_built_every_row() {
    let long = |word: &str| format!("{word} {}", "long ".repeat(200));
    let texts = [
        (false, "label", long("Shown")),
        (true, "label", long("Indexed")),
        // Text that is not static stays whole, and so does a text of more
        // bytes than the limit but fewer characters.
        (true, "text area", long("Shown")),
        (false, "label", "é".repeat(400)),
        (false, "label", format!("{}\n- [9] end", long("Lines"))),
        (false, "label", String::new()),
    ];
    let late: Vec<_> = std::iter::repeat_n((false, "label", "Row x".to_owned()), 8)
        .chain(texts.clone())
        .collect();
    let trees = [
        tree(0, &[]),
        tree(9, &[]),
        tree(9, &texts),
        // The observations stop at their limit just before the long texts.
        tree(2 * MAX_OBSERVATIONS - 6, &late),
    ];
    let formats = [
        json!({}),
        json!({"verbose": true}),
        json!({"since": "latest"}),
        json!({"tree_format": "elements"}),
        json!({"tree_format": "both"}),
        json!({"full_output": true}),
        json!({"full_output": true, "tree_format": "markdown"}),
    ];
    let platforms = [
        Fake::<MACOS>::PLATFORM,
        Fake::<WINDOWS>::PLATFORM,
        Fake::<LINUX>::PLATFORM,
    ];
    for platform in platforms {
        for (rows, args) in trees
            .iter()
            .flat_map(|t| formats.iter().map(move |f| (t, f)))
        {
            for query in [None, Some("row 1|shown"), Some("LONG"), Some("absent")] {
                let store = Observations::default();
                let before = &rows[..rows.len() - rows.len().min(3)];
                for (id, rows) in [(1, before), (2, rows)] {
                    let expected = (id == 2)
                        .then(|| answer_from_every_row(&store, platform, rows, query, args));
                    let data = read(platform, rows, id, query, args, false);
                    let mut answer = wire::observe::window_response(data, &store);
                    let Some(mut expected) = expected else {
                        continue;
                    };
                    for answer in [&mut answer, &mut expected] {
                        let data = answer.structured_content.as_mut().unwrap();
                        data.as_object_mut().unwrap().remove("timings_ms");
                    }
                    assert_eq!(
                        serde_json::to_value(answer).unwrap(),
                        serde_json::to_value(expected).unwrap(),
                        "{platform:?} {} rows, {query:?}, {args}",
                        rows.len()
                    );
                }
            }
        }
    }
}

#[test]
fn a_text_only_projection_builds_only_rows_whose_text_may_be_cut() {
    let long = "long ".repeat(200);
    let rows = tree(40, &[(true, "label", long.clone()), (false, "label", long)]);
    let project = |text_only| {
        let nodes = TreeRows::new(rows.clone(), Row::node, |_| None);
        let (projection, _) = (nodes.project)(None, None, None, text_only);
        let observations = projection.observations.unwrap().len();
        (projection.total, projection.elements.len(), observations)
    };
    assert_eq!(project(false), (21, 21, 21));
    assert_eq!(project(true), (21, 1, 1));
}
