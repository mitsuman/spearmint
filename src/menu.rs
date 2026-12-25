//! Native macOS menu bar. Only compiled on macOS so Windows/Linux stay free of
//! GTK/AppKit menu dependencies.

use std::sync::Arc;

use eframe::egui;
use muda::accelerator::{Accelerator, Code, Modifiers};
use muda::{Menu, MenuEvent, MenuItem, PredefinedMenuItem, Submenu};

use crate::app::AppEvent;

fn item(id: &str, label: &str) -> MenuItem {
    MenuItem::with_id(id, label, true, None)
}

fn command_item(id: &str, label: &str, code: Code) -> MenuItem {
    MenuItem::with_id(
        id,
        label,
        true,
        Some(Accelerator::new(Modifiers::META, code)),
    )
}

pub fn build(tx: std::sync::mpsc::Sender<AppEvent>, ctx: egui::Context) -> Option<Menu> {
    // Menu events go through the same channel as filesystem/worker events, so
    // the UI wakes immediately even when the window is otherwise idle.
    MenuEvent::set_event_handler(Some(Arc::new(move |event: MenuEvent| {
        let _ = tx.send(AppEvent::Menu(event.id.0));
        ctx.request_repaint();
    })));

    let about = item("about", "Spearmint について");
    let preferences = command_item("settings", "設定…", Code::Comma);
    let quit = command_item("quit", "Spearmint を終了", Code::KeyQ);

    let app_menu = Submenu::with_items(
        "Spearmint",
        true,
        &[
            &about,
            &preferences,
            &PredefinedMenuItem::separator(),
            &PredefinedMenuItem::hide(None),
            &PredefinedMenuItem::hide_others(None),
            &PredefinedMenuItem::show_all(None),
            &PredefinedMenuItem::separator(),
            &quit,
        ],
    )
    .ok()?;

    let file_menu = Submenu::with_items(
        "ファイル",
        true,
        &[
            &item("new_folder", "新しいフォルダ…"),
            &item("jump", "パスを入力…"),
            &item("history", "履歴にジャンプ"),
            &item("favorites", "登録先にジャンプ"),
            &item("places", "場所へジャンプ"),
            &item("network", "ネットワークへ移動"),
            &item("refresh", "再読み込み"),
            &PredefinedMenuItem::separator(),
            &item("rename", "名前を変更…"),
            &item("delete", "ゴミ箱へ移動…"),
            &PredefinedMenuItem::separator(),
            &command_item("close_window", "ウインドウを閉じる", Code::KeyW),
        ],
    )
    .ok()?;

    let themes = Submenu::with_items(
        "テーマ",
        true,
        &[
            &item("theme_mint", "ミント"),
            &item("theme_amber", "アンバー"),
            &item("theme_sakura", "サクラ"),
        ],
    )
    .ok()?;

    let view_menu = Submenu::with_items(
        "表示",
        true,
        &[
            &item("toggle_hidden", "隠しファイルを切り替え"),
            &item("toggle_scanlines", "スキャンラインを切り替え"),
            &PredefinedMenuItem::separator(),
            &themes,
        ],
    )
    .ok()?;

    let window_menu = Submenu::with_items(
        "ウインドウ",
        true,
        &[
            &PredefinedMenuItem::minimize(None),
            &PredefinedMenuItem::maximize(None),
        ],
    )
    .ok()?;

    let help_menu =
        Submenu::with_items("ヘルプ", true, &[&item("help", "Spearmint ヘルプ")]).ok()?;

    let menu = Menu::new();
    menu.append_items(&[&app_menu, &file_menu, &view_menu, &window_menu, &help_menu])
        .ok()?;
    menu.init_for_nsapp();
    Some(menu)
}
