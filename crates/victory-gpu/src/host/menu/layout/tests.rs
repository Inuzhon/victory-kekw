use super::*;

#[test]
fn paints_a_page_with_empty_values_and_no_status_message() {
    let page = Page {
        category: Category::Maintenance,
        title: "",
        rows: vec![Row::action("Save for next start".into(), true)],
        first: 0,
        total: 1,
        about: "Settings are saved as they change.".into(),
        note: "",
        empty: "",
        back: false,
        help: "",
    };
    let canvas = Canvas::menu((WIDTH as u32, HEIGHT as u32), &page).expect("menu DIB");
    let pixels = canvas.pixels();
    assert_eq!(pixels.len(), (WIDTH * HEIGHT) as usize);
    assert_eq!(pixels[0] & 0x00ff_ffff, 0x181818);
    assert_eq!(pixels[(ROW_TOP * WIDTH + LIST) as usize] & 0x00ff_ffff, 0x3e3323);
}
