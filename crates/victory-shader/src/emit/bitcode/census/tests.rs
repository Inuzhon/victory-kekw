use super::Module;

#[test]
fn an_empty_module_takes_no_constants_over_back_edges() {
    assert!(Module::default().back_edge_constants().is_empty());
}
