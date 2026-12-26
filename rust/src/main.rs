#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod artwork;
mod geometry;
mod painting;

use gpui::{
    App, Bounds, Context, QuitMode, TitlebarOptions, Window, WindowBounds, WindowOptions,
    div, prelude::*, px, size,
};

struct Bridge;

impl Render for Bridge {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let theme = artwork::theme("midnight");
        div().size_full().bg(theme.bg).text_color(theme.text)
    }
}

fn main() -> anyhow::Result<()> {
    let outcome = std::rc::Rc::new(std::cell::RefCell::new(Ok(())));
    let result = outcome.clone();
    gpui_platform::application()
        .with_assets(artwork::Assets)
        .with_quit_mode(QuitMode::LastWindowClosed)
        .run(move |cx: &mut App| {
            let fonts = artwork::FONTS.iter().map(|(_, f, _)| std::borrow::Cow::Borrowed(*f)).collect();
            if let Err(error) = cx.text_system().add_fonts(fonts) {
                eprintln!("Font registration: {error}");
            }
            let bounds = Bounds::centered(None, size(px(1180.), px(760.)), cx);
            let opening = cx.open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    window_min_size: Some(size(px(980.), px(640.))),
                    titlebar: Some(TitlebarOptions {
                        title: Some("VRCast Bridge".into()),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                |_, cx| cx.new(|_| Bridge),
            );
            cx.spawn(async move |cx| match opening.await {
                Ok(_) => cx.update(|cx| cx.activate(true)),
                Err(error) => {
                    *result.borrow_mut() = Err(error.into());
                    cx.update(|cx| cx.quit());
                }
            }).detach();
        });
    outcome.replace(Ok(()))
}
