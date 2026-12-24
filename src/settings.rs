use crate::config::{AUDIO_FORMATS, Config, IMAGE_FORMATS, Output, VIDEO_FORMATS};
use crate::ui::*;
use anyhow::Result;
use gpui::{prelude::*, *};

type Field = fn(&mut Config) -> &mut Output;

const ROWS: [(&str, &[&str], Field); 3] = [
    ("Screenshots", IMAGE_FORMATS, |config| &mut config.image),
    ("Video recordings", VIDEO_FORMATS, |config| &mut config.video),
    ("Audio recordings", AUDIO_FORMATS, |config| &mut config.audio),
];

struct Settings {
    config: Config,
    error: Option<String>,
}

pub fn run() -> Result<()> {
    gpui_platform::application().with_assets(Assets).run(|cx| {
        let options = window_options("Screen Capture Settings", size(px(640.), px(430.)), cx);
        let opened = cx.open_window(options, |_, cx| cx.new(|_| Settings { config: Config::load(), error: None }));
        exit_if_failed(opened, cx);
    });
    Ok(())
}

impl Settings {
    fn change(&mut self, change: impl FnOnce(&mut Config), cx: &mut Context<Self>) {
        // The capture screen may have changed the file since this window opened.
        self.config = Config::load();
        change(&mut self.config);
        self.error = self.config.save().err().map(|error| format!("{error:#}"));
        cx.notify();
    }

    fn choose_folder(&mut self, field: Field, cx: &mut Context<Self>) {
        let answer = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Select".into()),
        });
        cx.spawn(async move |this, cx| {
            let answer = answer.await;
            this.update(cx, |this, cx| match answer {
                Ok(Ok(Some(paths))) => {
                    if let Some(path) = paths.into_iter().next() {
                        this.change(|config| field(config).dir = path, cx);
                    }
                }
                Ok(Err(error)) => {
                    this.error = Some(format!("{error:#}"));
                    cx.notify();
                }
                _ => {}
            })
        })
        .detach_and_log_err(cx);
    }
}

impl Render for Settings {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let rows = ROWS.into_iter().enumerate().map(|(row, (title, formats, field))| {
            let output = field(&mut self.config).clone();
            div()
                .flex()
                .flex_col()
                .gap_2()
                .p_3()
                .rounded_xl()
                .bg(rgb(PANEL))
                .child(
                    div().flex().items_center().child(div().flex_1().child(title)).children(
                        formats.iter().enumerate().map(|(i, format)| {
                            button(("format", row * 10 + i), output.format == **format)
                                .child(*format)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.change(|config| field(config).format = format.to_string(), cx)
                                }))
                        }),
                    ),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_sm()
                                .text_color(rgb(0xc0bfbc))
                                .child(output.dir.display().to_string()),
                        )
                        .child(
                            filled(("folder", row), RAISED)
                                .child("Choose folder…")
                                .on_click(cx.listener(move |this, _, _, cx| this.choose_folder(field, cx))),
                        ),
                )
        });
        let rows: Vec<_> = rows.collect();
        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(0x222226))
            .text_color(rgb(TEXT))
            .child(
                header()
                    .child(div().flex_1().pl_2().child("Screen Capture Settings"))
                    .child(no_drag(icon_button("close", "Close", false)).on_click(|_, window, _| window.remove_window())),
            )
            .child(div().flex().flex_col().gap_3().p_4().children(rows).children(
                self.error.clone().map(|error| div().text_color(rgb(0xff7b63)).child(error)),
            ))
    }
}
