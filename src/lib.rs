//! Horizon Live Translator — Standalone Native Mod (Traditional Chinese zh-TW).
//!
//! Translates server-sent chat, NPC dialogues, notifications, item tooltips/lore,
//! and entity/NPC name tags across all Minecraft servers while leaving vanilla
//! game menus and player IDs untouched.

mod engine;

use mod_api::{
    ClientChatReceivedEvent, ClientHost, ClientSetupEvent, Command, CommandEvent, Flow, Hooks,
    InputKeyEvent, ItemTooltipEvent, KeyAction, LoopContext, PlayerTabListNameFormatEvent,
    RegisterClientCommandsEvent, RenderNameTagEvent, Text, text::TextContent,
};

#[derive(Default)]
pub struct LiveTranslator;

#[mod_api::horizon_mod]
impl Hooks for LiveTranslator {
    fn client_setup(&self, _host: &mut dyn ClientHost, _event: &mut ClientSetupEvent) {
        engine::init_default();
    }

    fn register_client_commands(
        &self,
        _host: &mut dyn ClientHost,
        event: &mut RegisterClientCommandsEvent<'_>,
    ) {
        event.commands.push(Command::new("tr"));
        event.commands.push(Command::new("tr open"));
        event.commands.push(Command::new("tr toggle"));
        event.commands.push(Command::new("tr reload"));
        event.commands.push(Command::new("tr provider <name:word>"));
        event.commands.push(Command::new("tr model <name:word>"));
        event.commands.push(Command::new("tr key <value:greedy>"));
        event.commands.push(Command::new("tr url <value:greedy>"));
    }

    fn command(&self, host: &mut dyn ClientHost, event: &mut CommandEvent<'_>) -> Flow {
        let cmd = event.command.trim();
        let rest = if cmd == "tr" {
            ""
        } else if let Some(after) = cmd.strip_prefix("tr ") {
            after.trim()
        } else {
            return Flow::Continue;
        };

        if rest.is_empty() {
            for line in engine::status_summary() {
                let _ = host.chat_line(Text::literal(line));
            }
            return Flow::Cancel;
        }

        let (sub, arg) = match rest.split_once(' ') {
            Some((s, a)) => (s.trim(), a.trim()),
            None => (rest, ""),
        };

        let reply = match sub {
            "open" => format!("§b[翻譯模組] {}", engine::open_config_file()),
            "toggle" => {
                if engine::toggle_enabled() {
                    "§a[翻譯模組] 已開啟即時繁體中文翻譯 (按 F8 切換原文)".to_owned()
                } else {
                    "§e[翻譯模組] 已切換為英文原文 (按 F8 重新開啟翻譯)".to_owned()
                }
            }
            "reload" => format!("§b[翻譯模組] {}", engine::reload_config()),
            "provider" => format!("§a[翻譯模組] {}", engine::set_provider(arg)),
            "model" => format!("§a[翻譯模組] {}", engine::set_model(arg)),
            "key" => format!("§a[翻譯模組] {}", engine::set_api_key(arg)),
            "url" => format!("§a[翻譯模組] {}", engine::set_base_url(arg)),
            _ => "§e[翻譯模組] 未知子指令，請輸入 §f/tr §e查看用法".to_owned(),
        };
        let _ = host.chat_line_tagged("translator_status", Text::literal(reply));
        Flow::Cancel
    }

    fn client_chat_received(
        &self,
        _host: &mut dyn ClientHost,
        event: &mut ClientChatReceivedEvent<'_>,
    ) -> Flow {
        translate_mod_text(event.message);
        Flow::Continue
    }

    fn item_tooltip(&self, _host: &dyn ClientHost, event: &mut ItemTooltipEvent<'_>) {
        for (line, _color) in event.lines.iter_mut() {
            translate_mod_text(line);
        }
    }

    fn render_name_tag(&self, _host: &dyn ClientHost, event: &mut RenderNameTagEvent<'_>) {
        if let Some(current) = event.text.as_deref()
            && let Some(translated) = engine::translate_plain(current)
        {
            *event.text = Some(translated);
        }
    }

    fn player_tab_list_name_format(
        &self,
        _host: &dyn LoopContext,
        event: &mut PlayerTabListNameFormatEvent<'_>,
    ) {
        engine::register_player_name(event.name);
    }

    fn input_key(&self, host: &mut dyn ClientHost, event: &mut InputKeyEvent<'_>) {
        if event.action != KeyAction::Press {
            return;
        }
        if event.key == "key.keyboard.f8" {
            let enabled = engine::toggle_enabled();
            let msg = if enabled {
                "§a[翻譯模組] 已開啟即時繁體中文翻譯 (按 F8 切換原文 / F9 重載設定)"
            } else {
                "§e[翻譯模組] 已切換為英文原文 (按 F8 重新開啟翻譯)"
            };
            let _ = host.chat_line_tagged("translator_status", Text::literal(msg));
        } else if event.key == "key.keyboard.f9" {
            let status = engine::reload_config();
            let _ = host.chat_line_tagged(
                "translator_status",
                Text::literal(format!("§b[翻譯模組] {status}")),
            );
        }
    }
}

/// Walks a `mod_api::Text` component tree iteratively, translating literal text nodes
/// in-place while preserving all styles, colors, click/hover events, and vanilla
/// `Translatable` keys.
fn translate_mod_text(root: &mut Text) {
    if !engine::is_enabled() {
        return;
    }
    let mut stack: Vec<&mut Text> = vec![root];
    while let Some(node) = stack.pop() {
        match &mut node.content {
            TextContent::Literal(s) => {
                if let Some(translated) = engine::translate_plain(s) {
                    *s = translated;
                }
            }
            TextContent::Translatable { arguments, .. } => {
                for arg in arguments.iter_mut() {
                    stack.push(arg);
                }
            }
            _ => {}
        }
        for child in node.children.iter_mut() {
            stack.push(child);
        }
    }
}
