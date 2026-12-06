// `Element` and `Hooks` are referenced in the `#[component]` fn signatures
// below at the source-text level, but the macro re-quotes those signature
// positions using fully-qualified `::ntui::Element` / `::ntui::Hooks` paths
// rather than the user's local idents, so rustc sees these two imports as
// structurally unused despite being semantically required by the surface
// syntax the macro accepts.
#[allow(unused_imports)]
use ntui::{Element, FlexDirection, Hooks, Node, component, element};

#[derive(Clone, PartialEq, Default)]
struct BadgeProps {
    label: String,
}

/// Renders a bracketed label, e.g. `[hello]`.
#[component]
fn Badge(props: &BadgeProps, _hooks: &mut Hooks) -> Element {
    element! { Text(content: format!("[{}]", props.label)) }
}

#[component]
fn NoProps(_hooks: &mut Hooks) -> Element {
    element! { Text(content: "static") }
}

#[test]
#[allow(clippy::useless_vec)]
fn element_macro_builds_hosts_components_keys_and_splices() {
    let items = vec!["x", "y"];
    let el = element! {
        View(flex_direction: FlexDirection::Column, gap: (1)) {
            Badge(label: "hello", key: "b1")
            NoProps
            #(items.iter().map(|i| element! { Text(content: *i, key: *i) }))
        }
    };
    let Node::View { props, children } = &el.node else {
        panic!("expected View")
    };
    assert_eq!(props.gap, 1);
    assert_eq!(children.len(), 4);
    assert_eq!(children[0].key.as_deref(), Some("b1"));
    assert!(matches!(children[1].node, Node::Component(_)));
    assert_eq!(children[2].key.as_deref(), Some("x"));
}

#[test]
fn bare_component_form_works_as_render_root() {
    let el = element!(NoProps);
    assert!(matches!(el.node, Node::Component(_)));
}

#[test]
#[rustfmt::skip] // rustfmt would rewrite the explicit form into shorthand, gutting the comparison
fn prop_field_shorthand_matches_explicit_form() {
    // `Badge(label)` must mean `Badge(label: label)` — rustfmt normalizes
    // struct-literal-shaped macro bodies toward shorthand, so the macro
    // has to accept what rustfmt writes.
    let label = String::from("hello");
    let shorthand = element!(Badge(label));
    let label = String::from("hello");
    let explicit = element!(Badge(label: label));
    let (Node::Component(a), Node::Component(b)) = (&shorthand.node, &explicit.node) else {
        panic!("expected components")
    };
    assert!(a.props_eq(b.as_ref()));
}

#[test]
#[rustfmt::skip] // rustfmt would normalize the explicit props below into shorthand
fn shorthand_and_explicit_props_mix_on_a_real_widget() {
    // `Table(headers, rows, widths)` is the shape a dashboard writes when its
    // locals are named after the props; it must render the same frame as
    // the spelled-out form, including when mixed with `name: expr` props and
    // with a shorthand `key`.
    use ntui::testing::TestTerminal;
    use ntui::widgets::{Table, TableProps};

    let headers = vec!["user".to_string(), "state".to_string()];
    let rows = vec![vec!["alice".to_string(), "active".to_string()]];
    let widths = vec![8u16, 8];
    let key = "sessions";

    let (h2, r2, w2) = (headers.clone(), rows.clone(), widths.clone());
    let explicit = element! {
        View {
            Table(headers: h2, rows: r2, widths: w2, selected: Some(0), key: "sessions")
        }
    };
    let shorthand = element! {
        View {
            Table(headers, rows, widths, selected: Some(0), key)
        }
    };
    let a = TestTerminal::new(30, 4, shorthand).unwrap();
    let b = TestTerminal::new(30, 4, explicit).unwrap();
    assert!(a.frame_text().contains("alice"), "{}", a.frame_text());
    assert_eq!(a.frame_text(), b.frame_text());
}
