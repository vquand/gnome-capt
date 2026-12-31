use crate::config::{AUDIO_FORMATS, Config, IMAGE_FORMATS, Output, VIDEO_FORMATS};
use crate::ui::*;
use anyhow::Result;
use gpui::{prelude::*, *};

type Field = fn(&mut Config) -> &mut Output;

const ROWS: [(&str, &str, &str, &[&str], Field); 3] = [
    ("Screenshots", "Choose the format and folder for saved images.", "camera", IMAGE_FORMATS, |config| &mut config.image),
    ("Video recordings", "Choose the format and folder for recorded videos.", "video", VIDEO_FORMATS, |config| &mut config.video),
    ("Audio recordings", "Choose the format and folder for recorded sound.", "sound", AUDIO_FORMATS, |config| &mut config.audio),
];

const WINDOW: u32 = 0x242424;
const CARD: u32 = 0x303030;
const CARD_BORDER: u32 = 0x454545;
const MUTED: u32 = 0x9a9996;
const BUTTON: u32 = 0x3d3d3d;

struct Settings {
    config: Config,
    error: Option<String>,
}

pub fn run() -> Result<()> {
    gpui_platform::application().with_assets(Assets).run(|cx| {
        let options = window_options("Screen Capture Settings", size(px(680.), px(640.)), cx);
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
        let rows: Vec<_> = ROWS
            .into_iter()
            .enumerate()
            .map(|(row, (title, subtitle, icon_name, formats, field))| {
                let output = field(&mut self.config).clone();
                let path = output.dir.display().to_string();
                let formats = div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .p_1()
                    .rounded_lg()
                    .bg(rgb(WINDOW))
                    .children(formats.iter().enumerate().map(|(i, format)| {
                        button(("format", row * 10 + i), output.format == **format)
                            .h(px(30.))
                            .px_3()
                            .child(*format)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.change(|config| field(config).format = format.to_string(), cx)
                            }))
                    }));
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_3()
                            .px_1()
                            .child(
                                div()
                                    .size(px(36.))
                                    .rounded_lg()
                                    .bg(rgb(CARD))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .child(icon(icon_name)),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_1()
                                    .child(div().text_lg().font_weight(FontWeight::SEMIBOLD).child(title))
                                    .child(div().text_sm().text_color(rgb(MUTED)).child(subtitle)),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .rounded_xl()
                            .bg(rgb(CARD))
                            .border_1()
                            .border_color(rgb(CARD_BORDER))
                            .overflow_hidden()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap_4()
                                    .px_4()
                                    .py_3()
                                    .child(
                                        div()
                                            .flex()
                                            .flex_col()
                                            .gap_1()
                                            .child("Format")
                                            .child(div().text_sm().text_color(rgb(MUTED)).child("File type for new captures")),
                                    )
                                    .child(formats),
                            )
                            .child(div().h(px(1.)).mx_4().bg(rgb(CARD_BORDER)))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap_4()
                                    .px_4()
                                    .py_3()
                                    .child(
                                        div()
                                            .flex()
                                            .flex_1()
                                            .items_center()
                                            .gap_3()
                                            .min_w_0()
                                            .child(
                                                div()
                                                    .size(px(36.))
                                                    .rounded_lg()
                                                    .bg(rgb(WINDOW))
                                                    .flex()
                                                    .items_center()
                                                    .justify_center()
                                                    .child(icon("folder").text_color(rgb(MUTED))),
                                            )
                                            .child(
                                                div()
                                                    .flex()
                                                    .flex_col()
                                                    .flex_1()
                                                    .gap_1()
                                                    .min_w_0()
                                                    .child("Folder")
                                                    .child(div().text_sm().text_color(rgb(MUTED)).truncate().child(path)),
                                            ),
                                    )
                                    .child(
                                        clickable(("folder", row))
                                            .h(px(32.))
                                            .px_3()
                                            .rounded_lg()
                                            .bg(rgb(BUTTON))
                                            .border_1()
                                            .border_color(rgb(0x555555))
                                            .hover(|style| style.bg(rgb(0x4a4a4a)))
                                            .child(icon("folder"))
                                            .child("Choose Folder…")
                                            .on_click(cx.listener(move |this, _, _, cx| this.choose_folder(field, cx))),
                                    ),
                            ),
                    )
            })
            .collect();
        let error = self.error.clone().map(|error| {
            div()
                .p_3()
                .rounded_lg()
                .bg(rgb(0x3a2020))
                .border_1()
                .border_color(rgb(0x7a2e2e))
                .text_sm()
                .text_color(rgb(0xffb4a8))
                .child(error)
        });
        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(WINDOW))
            .text_color(rgb(TEXT))
            .child(
                header()
                    .h(px(48.))
                    .px_3()
                    .bg(rgb(CARD))
                    .border_b_1()
                    .border_color(rgb(0x1d1d1d))
                    .child(div().size(px(34.)))
                    .child(div().flex_1().text_center().text_lg().font_weight(FontWeight::SEMIBOLD).child("Settings"))
                    .child(
                        no_drag(icon_button("close", "Close", false).size(px(34.)).rounded_full())
                            .on_click(|_, window, _| window.remove_window()),
                    ),
            )
            .child(
                div().id("settings-content").flex_1().overflow_y_scroll().child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_5()
                        .px_6()
                        .py_5()
                        .children(rows)
                        .when_some(error, |root, error| root.child(error))
                        .child(
                            div()
                                .text_sm()
                                .text_color(rgb(MUTED))
                                .text_center()
                                .child("Changes are saved automatically."),
                        ),
                ),
            )
    }
}
