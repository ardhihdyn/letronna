use std::sync::{Arc, Mutex};

use gpui::{
    ClickEvent, Context, IntoElement, Modifiers, MouseButton, ParentElement as _, Render,
    Styled as _, TestAppContext, Window, div, point, px,
};
use gpui_base::{TextSelectionLayer, TextView};

#[derive(Default)]
struct Links {
    buttons: Arc<Mutex<Vec<MouseButton>>>,
}

impl Render for Links {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let buttons = self.buttons.clone();
        div().size_full().child(TextSelectionLayer).child(
            div().w(px(320.)).h(px(40.)).child(
                TextView::markdown("link", "[a link](https://example.com/) plain text")
                    .selectable(true)
                    .on_link_click(move |url, event, _, _| {
                        assert_eq!(url.as_str(), "https://example.com/");
                        if let ClickEvent::Mouse(click) = event {
                            buttons.lock().unwrap().push(click.down.button);
                        }
                    }),
            ),
        )
    }
}

#[gpui::test]
fn right_click_reaches_the_link_once_and_leaves_normal_clicks_intact(cx: &mut TestAppContext) {
    cx.update(gpui_base::init);
    let (view, cx) = cx.add_window_view(|_, _| Links::default());
    cx.run_until_parked();
    cx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    for (x, button) in [
        (5., MouseButton::Right),
        (80., MouseButton::Right),
        (5., MouseButton::Left),
    ] {
        let at = point(px(x), px(12.));
        cx.simulate_mouse_down(at, button, Modifiers::default());
        cx.simulate_mouse_up(at, button, Modifiers::default());
    }
    cx.update(|_, cx| {
        assert_eq!(
            *view.read(cx).buttons.lock().unwrap(),
            [MouseButton::Right, MouseButton::Left]
        );
    });
}
