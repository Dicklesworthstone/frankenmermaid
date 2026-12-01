//! Graphviz node hyperlinks and tooltips use creation-time defaults, but their
//! \N, \G and \L substitutions refer to the completed graph.
use std::sync::Arc;

use super::{DotAttributeIter, IrBuilder};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct DotNodeLinks {
    href: Option<Arc<str>>,
    url: Option<Arc<str>>,
    target: Option<Arc<str>>,
    tooltip: Option<Arc<str>>,
}

impl DotNodeLinks {
    pub(super) fn update(state: &mut Option<Box<Self>>, attrs: &str) {
        for (key, raw) in DotAttributeIter::new(attrs) {
            let slot = if key.eq_ignore_ascii_case("href") {
                &mut state.get_or_insert_with(Box::default).href
            } else if key.eq_ignore_ascii_case("url") {
                &mut state.get_or_insert_with(Box::default).url
            } else if key.eq_ignore_ascii_case("target") {
                &mut state.get_or_insert_with(Box::default).target
            } else if key.eq_ignore_ascii_case("tooltip") {
                &mut state.get_or_insert_with(Box::default).tooltip
            } else {
                continue;
            };
            let raw = raw.trim();
            let value = raw.strip_prefix('"').and_then(|s| s.strip_suffix('"')).unwrap_or(raw);
            *slot = (!value.is_empty()).then(|| Arc::from(value));
        }
    }

    pub(super) fn apply(&self, index: usize, graph_name: &str, builder: &mut IrBuilder) {
        let ir = builder.ir();
        let node = &ir.nodes[index];
        let label = node.label.and_then(|id| ir.labels.get(id.0))
            .map_or(node.id.as_str(), |label| label.text.as_str());
        let expand = |value: &str| expand_node_escapes(value, &node.id, graph_name, label);
        // Graphviz's nonempty href takes precedence over URL, regardless of declaration order.
        let mut href = self.href.as_deref().or(self.url.as_deref()).map(expand)
            .filter(|value| !value.trim().is_empty());
        let tooltip = self.tooltip.as_deref().map(expand).filter(|value| !value.is_empty());
        let target = self.target.as_deref().map(expand).filter(|value| !value.is_empty());
        if href.as_deref().is_some_and(|url| !fm_core::is_safe_link_target(url, builder.sanitize_mode())) {
            let warning = format!("DOT node '{}' has a blocked link target", node.id);
            builder.add_warning(warning);
            href = None;
        }
        if href.is_some() || tooltip.is_some() {
            let interaction = builder.ir_mut().nodes[index].interaction_mut();
            // DOT's default browsing context is the current frame. An absent target in the
            // shared Mermaid IR selects a new tab, so express the DOT default explicitly.
            interaction.link_target = href.as_ref().map(|_| target.unwrap_or_else(|| "_self".to_owned()));
            interaction.href = href;
            interaction.tooltip = tooltip;
        }
    }
}

fn expand_node_escapes(raw: &str, node: &str, graph: &str, label: &str) -> String {
    if !raw.contains('\\') {
        return raw.to_owned();
    }
    let mut result = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some('N') => result.push_str(node),
                Some('G') => result.push_str(graph),
                Some('L') => result.push_str(label),
                Some('\n') => {}
                Some(escaped) => result.push(escaped),
                None => result.push('\\'),
            }
        } else {
            result.push(ch);
        }
    }
    result
}

#[cfg(test)]
mod tests {
    #[test]
    fn dot_links_follow_scope_and_use_the_final_label() {
        let source = r#"strict digraph "Build Map" {
            node [URL="https://example.org/\G/\N#\L", target=_blank, tooltip="View \N"];
            "a:b":out -> b;
            subgraph cluster_sub {
                node [href="/inside/\N", target=_parent];
                b -> c -> inside;
            }
            node [URL="/later/\N", target=""];
            c -> d;
            "a:b" [label="Build tool"];
            b [URL="/alternate", href="/preferred", tooltip=""];
            c [href="", target="_top"];
        }"#;
        let parsed = crate::parse(source);
        assert!(parsed.warnings.is_empty(), "{:?}", parsed.warnings);
        let node = |id| parsed.ir.nodes.iter().find(|node| node.id == id).unwrap();
        assert_eq!(node("a:b").href(), Some("https://example.org/Build Map/a:b#Build tool"));
        assert_eq!(node("a:b").link_target(), Some("_blank"));
        assert_eq!(node("a:b").tooltip(), Some("View a:b"));
        assert_eq!(node("b").href(), Some("/preferred"));
        assert_eq!(node("b").tooltip(), None);
        assert_eq!(node("c").href(), Some("https://example.org/Build Map/c#c"));
        assert_eq!(node("c").link_target(), Some("_top"));
        assert_eq!(node("inside").href(), Some("/inside/inside"));
        assert_eq!(node("inside").link_target(), Some("_parent"));
        assert_eq!(node("d").href(), Some("/later/d"));
        assert_eq!(node("d").link_target(), Some("_self"));
    }

    #[test]
    fn dot_links_can_be_cleared_and_are_checked_after_substitution() {
        let parsed = crate::parse(r#"digraph {
            node [URL="https://example.org"]; a -> b -> c;
            a [href="\L", label="file:private", tooltip="Read only"];
            b [URL="", target="_blank", tooltip="standalone"];
            c [URL=""];
        }"#);
        assert!(parsed.warnings.iter().any(|s| s.contains("blocked link target")));
        let nodes = &parsed.ir.nodes;
        assert!(nodes.iter().all(|n| n.href().is_none() && n.link_target().is_none()));
        assert_eq!(nodes[0].tooltip(), Some("Read only"));
        assert_eq!(nodes[1].tooltip(), Some("standalone"));
        assert!(nodes[2].interaction.is_none());
    }
}
