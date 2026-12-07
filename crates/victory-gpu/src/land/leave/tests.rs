#[test]
fn a_list_reads_as_the_census_prints_it() {
    let list = super::parse("# from lr2\n0x97d500000+0x100000 12/12, 0x97d580000+0x100000\nnot a range\n0xaeb000000+0x0\n");
    assert_eq!(list, vec![(0x97d500000, 0x97d680000)]);
}
