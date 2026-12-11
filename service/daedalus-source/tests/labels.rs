//! Every node this crate registers has a short title for a node editor, and a config field with a
//! real range says so in its rule.

use daedalus_types::Literal;
use lemnos_daedalus_source::NODES;

#[test]
fn every_registered_node_has_a_short_title_in_plain_words() {
    for node in NODES {
        let decl = node.decl;
        let label = decl.label;
        assert!(!label.is_empty(), "node `{}` has no title", decl.id);
        assert!(
            label.len() <= 20,
            "node `{}` title `{label}` is long",
            decl.id
        );
        assert!(
            !label.contains('.') && !label.to_ascii_lowercase().contains("lemnos"),
            "node `{}` title `{label}` reads as an id",
            decl.id
        );
    }
    let mut labels: Vec<_> = NODES.iter().map(|node| node.decl.label).collect();
    labels.sort_unstable();
    labels.dedup();
    assert_eq!(
        labels.len(),
        NODES.len(),
        "two nodes share a title: {labels:?}"
    );
}

fn min_of(id: &str, field: &str) -> Option<Literal<'static>> {
    let decl = NODES.iter().find(|node| node.decl.id == id).unwrap().decl;
    let port = decl
        .config
        .iter()
        .flat_map(|config| config.fields)
        .find(|port| port.name == field)
        .unwrap_or_else(|| panic!("`{id}` has no config field `{field}`"));
    port.rule.min
}

#[test]
fn a_period_and_a_refresh_state_the_least_the_feeds_take() {
    assert_eq!(
        min_of("lemnos.read", "period_us"),
        Some(Literal::Int(1_000))
    );
    assert_eq!(
        min_of("lemnos.catalog", "refresh_ms"),
        Some(Literal::Int(50))
    );
}
