//! Interactive TUI form/URL card state & Ratatui renderer for standard ACP `elicitation/create`
//! requests (supports multi-question tabs, `oneOf`/`enum` single-select, `array` multi-select,
//! paired `*_other` custom text inputs, booleans, free text, and URL mode).

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph, Wrap};
use serde_json::{Map, Value};

use crate::app::terminal::RenderTarget;
use crate::app::util::truncate_single_line;
use workbench_proto::{ElicitationDecision, ElicitationMode, ElicitationSummary};

#[derive(Debug, Clone)]
pub(super) struct ChoiceOption {
    pub value: String,
    pub label: String,
}

#[derive(Debug, Clone)]
pub(super) enum ElicitationFieldKind {
    SingleChoice {
        options: Vec<ChoiceOption>,
        selected: usize,
        other_key: Option<String>,
        other_text: String,
        editing_other: bool,
    },
    MultiChoice {
        options: Vec<ChoiceOption>,
        checked: Vec<bool>,
        cursor: usize,
        other_key: Option<String>,
        other_text: String,
        editing_other: bool,
    },
    Bool {
        value: bool,
    },
    Text {
        value: String,
    },
}

#[derive(Debug, Clone)]
pub(super) struct ElicitationField {
    pub key: String,
    pub title: String,
    pub required: bool,
    pub kind: ElicitationFieldKind,
}

/// Interactive form/URL state for the currently front-most [`ElicitationSummary`].
#[derive(Debug, Clone)]
pub(super) struct ElicitationFormState {
    pub elicitation_id: String,
    pub mode: ElicitationMode,
    pub message: String,
    pub url: Option<String>,
    pub fields: Vec<ElicitationField>,
    pub active_idx: usize,
}

pub(super) enum ElicitationKeyOutcome {
    Continue,
    Resolve(ElicitationDecision),
}

impl ElicitationFormState {
    pub(super) fn from_summary(summary: &ElicitationSummary) -> Self {
        let mut fields = Vec::new();
        if summary.mode == ElicitationMode::Form
            && let Some(schema) = summary.requested_schema.as_ref()
            && let Some(props) = schema.get("properties").and_then(Value::as_object)
        {
            let required_set: Vec<String> = schema
                .get("required")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(ToOwned::to_owned))
                        .collect()
                })
                .unwrap_or_default();

            // Collect paired `<key>_other` string properties so they render inline with `<key>`.
            let mut paired_other_keys = std::collections::HashSet::new();
            for key in props.keys() {
                if let Some(base) = key.strip_suffix("_other")
                    && props.contains_key(base)
                {
                    paired_other_keys.insert(key.clone());
                }
            }

            let mut keys: Vec<&String> = props
                .keys()
                .filter(|k| !paired_other_keys.contains(*k))
                .collect();
            keys.sort_by(|a, b| question_key_order(a).cmp(&question_key_order(b)));

            for key in keys {
                let prop = &props[key];
                let title = prop
                    .get("title")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(key.as_str())
                    .to_owned();
                let required = required_set.iter().any(|r| r == key);
                let other_key = {
                    let candidate = format!("{key}_other");
                    paired_other_keys.contains(&candidate).then_some(candidate)
                };
                let kind = parse_field_kind(prop, other_key);
                fields.push(ElicitationField {
                    key: key.clone(),
                    title,
                    required,
                    kind,
                });
            }
        }

        Self {
            elicitation_id: summary.elicitation_id.clone(),
            mode: summary.mode,
            message: summary.message.clone(),
            url: summary.url.clone(),
            fields,
            active_idx: 0,
        }
    }

    pub(super) fn desired_height(&self) -> u16 {
        if self.mode == ElicitationMode::Url || self.fields.is_empty() {
            return 6;
        }
        let field = &self.fields[self.active_idx];
        let body_rows: u16 = match &field.kind {
            ElicitationFieldKind::SingleChoice {
                options, other_key, ..
            }
            | ElicitationFieldKind::MultiChoice {
                options, other_key, ..
            } => {
                let extra = u16::from(other_key.is_some());
                (options.len() as u16 + extra).clamp(2, 7)
            }
            ElicitationFieldKind::Bool { .. } => 2,
            ElicitationFieldKind::Text { .. } => 3,
        };
        // border (2) + title/tabs (1..2) + body + footer (1)
        let tab_rows = if self.fields.len() > 1 { 2 } else { 1 };
        (2 + tab_rows + body_rows + 1).clamp(7, 13)
    }

    pub(super) fn build_accept_content(&self) -> Map<String, Value> {
        let mut content = Map::new();
        for field in &self.fields {
            match &field.kind {
                ElicitationFieldKind::SingleChoice {
                    options,
                    selected,
                    other_key,
                    other_text,
                    ..
                } => {
                    let trimmed_other = other_text.trim();
                    if let Some(ok) = other_key
                        && !trimmed_other.is_empty()
                    {
                        content.insert(ok.clone(), Value::String(trimmed_other.to_owned()));
                        // If the selected index is the synthetic "Other" row, still satisfy required
                        // parent key with the custom text if no option matches.
                        if *selected < options.len() {
                            content.insert(
                                field.key.clone(),
                                Value::String(options[*selected].value.clone()),
                            );
                        } else if field.required {
                            content
                                .insert(field.key.clone(), Value::String(trimmed_other.to_owned()));
                        }
                    } else if let Some(opt) = options.get(*selected) {
                        content.insert(field.key.clone(), Value::String(opt.value.clone()));
                    }
                }
                ElicitationFieldKind::MultiChoice {
                    options,
                    checked,
                    other_key,
                    other_text,
                    ..
                } => {
                    let selected_vals: Vec<Value> = options
                        .iter()
                        .zip(checked.iter())
                        .filter(|&(_, &on)| on)
                        .map(|(opt, _)| Value::String(opt.value.clone()))
                        .collect();
                    content.insert(field.key.clone(), Value::Array(selected_vals));
                    let trimmed_other = other_text.trim();
                    if let Some(ok) = other_key
                        && !trimmed_other.is_empty()
                    {
                        content.insert(ok.clone(), Value::String(trimmed_other.to_owned()));
                    }
                }
                ElicitationFieldKind::Bool { value } => {
                    content.insert(field.key.clone(), Value::Bool(*value));
                }
                ElicitationFieldKind::Text { value } => {
                    content.insert(field.key.clone(), Value::String(value.clone()));
                }
            }
        }
        content
    }

    pub(super) fn handle_key(&mut self, key: KeyEvent) -> ElicitationKeyOutcome {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl && key.code == KeyCode::Char('c') {
            return ElicitationKeyOutcome::Resolve(ElicitationDecision::Cancel);
        }

        // URL mode or schemaless confirmation prompt
        if self.mode == ElicitationMode::Url || self.fields.is_empty() {
            return match key.code {
                KeyCode::Enter | KeyCode::Char('y') | KeyCode::Char('Y') => {
                    ElicitationKeyOutcome::Resolve(ElicitationDecision::Accept {
                        content: Map::new(),
                    })
                }
                KeyCode::Char('d') | KeyCode::Char('D') | KeyCode::Char('n') => {
                    ElicitationKeyOutcome::Resolve(ElicitationDecision::Decline)
                }
                KeyCode::Esc => ElicitationKeyOutcome::Resolve(ElicitationDecision::Cancel),
                _ => ElicitationKeyOutcome::Continue,
            };
        }

        // Tab / Shift+Tab switch between multi-question fields
        if key.code == KeyCode::Tab && self.fields.len() > 1 {
            if key.modifiers.contains(KeyModifiers::SHIFT) {
                self.active_idx = if self.active_idx == 0 {
                    self.fields.len() - 1
                } else {
                    self.active_idx - 1
                };
            } else {
                self.active_idx = (self.active_idx + 1) % self.fields.len();
            }
            return ElicitationKeyOutcome::Continue;
        }
        if key.code == KeyCode::BackTab && self.fields.len() > 1 {
            self.active_idx = if self.active_idx == 0 {
                self.fields.len() - 1
            } else {
                self.active_idx - 1
            };
            return ElicitationKeyOutcome::Continue;
        }

        let field_count = self.fields.len();
        let is_last = self.active_idx + 1 >= field_count;
        let field = &mut self.fields[self.active_idx];

        match &mut field.kind {
            ElicitationFieldKind::SingleChoice {
                options,
                selected,
                other_key,
                other_text,
                editing_other,
            } => {
                let has_other = other_key.is_some();
                let total_rows = options.len() + usize::from(has_other);
                if *editing_other {
                    match key.code {
                        KeyCode::Esc => {
                            *editing_other = false;
                            ElicitationKeyOutcome::Continue
                        }
                        KeyCode::Enter => {
                            *editing_other = false;
                            if is_last {
                                ElicitationKeyOutcome::Resolve(ElicitationDecision::Accept {
                                    content: self.build_accept_content(),
                                })
                            } else {
                                self.active_idx += 1;
                                ElicitationKeyOutcome::Continue
                            }
                        }
                        KeyCode::Backspace => {
                            other_text.pop();
                            ElicitationKeyOutcome::Continue
                        }
                        KeyCode::Char(c) if !ctrl => {
                            other_text.push(c);
                            ElicitationKeyOutcome::Continue
                        }
                        _ => ElicitationKeyOutcome::Continue,
                    }
                } else {
                    match key.code {
                        KeyCode::Esc => ElicitationKeyOutcome::Resolve(ElicitationDecision::Cancel),
                        KeyCode::Char('d') | KeyCode::Char('D') => {
                            ElicitationKeyOutcome::Resolve(ElicitationDecision::Decline)
                        }
                        KeyCode::Up | KeyCode::Char('k') => {
                            if total_rows > 0 {
                                *selected = if *selected == 0 {
                                    total_rows - 1
                                } else {
                                    *selected - 1
                                };
                            }
                            ElicitationKeyOutcome::Continue
                        }
                        KeyCode::Down | KeyCode::Char('j') => {
                            if total_rows > 0 {
                                *selected = (*selected + 1) % total_rows;
                            }
                            ElicitationKeyOutcome::Continue
                        }
                        KeyCode::Left if field_count > 1 => {
                            self.active_idx = self.active_idx.saturating_sub(1);
                            ElicitationKeyOutcome::Continue
                        }
                        KeyCode::Right if field_count > 1 => {
                            self.active_idx = (self.active_idx + 1).min(field_count - 1);
                            ElicitationKeyOutcome::Continue
                        }
                        KeyCode::Char('o') | KeyCode::Char('O') if has_other => {
                            *selected = options.len();
                            *editing_other = true;
                            ElicitationKeyOutcome::Continue
                        }
                        KeyCode::Char(c) if c.is_ascii_digit() && c != '0' => {
                            let idx = (c as u8 - b'1') as usize;
                            if idx < options.len() {
                                *selected = idx;
                                if is_last {
                                    return ElicitationKeyOutcome::Resolve(
                                        ElicitationDecision::Accept {
                                            content: self.build_accept_content(),
                                        },
                                    );
                                }
                                self.active_idx += 1;
                            } else if has_other && idx == options.len() {
                                *selected = options.len();
                                *editing_other = true;
                            }
                            ElicitationKeyOutcome::Continue
                        }
                        KeyCode::Enter => {
                            if has_other && *selected == options.len() && other_text.is_empty() {
                                *editing_other = true;
                                return ElicitationKeyOutcome::Continue;
                            }
                            if is_last {
                                ElicitationKeyOutcome::Resolve(ElicitationDecision::Accept {
                                    content: self.build_accept_content(),
                                })
                            } else {
                                self.active_idx += 1;
                                ElicitationKeyOutcome::Continue
                            }
                        }
                        _ => ElicitationKeyOutcome::Continue,
                    }
                }
            }
            ElicitationFieldKind::MultiChoice {
                options,
                checked,
                cursor,
                other_key,
                other_text,
                editing_other,
            } => {
                let has_other = other_key.is_some();
                let total_rows = options.len() + usize::from(has_other);
                if *editing_other {
                    match key.code {
                        KeyCode::Esc => {
                            *editing_other = false;
                            ElicitationKeyOutcome::Continue
                        }
                        KeyCode::Enter => {
                            *editing_other = false;
                            if is_last {
                                ElicitationKeyOutcome::Resolve(ElicitationDecision::Accept {
                                    content: self.build_accept_content(),
                                })
                            } else {
                                self.active_idx += 1;
                                ElicitationKeyOutcome::Continue
                            }
                        }
                        KeyCode::Backspace => {
                            other_text.pop();
                            ElicitationKeyOutcome::Continue
                        }
                        KeyCode::Char(c) if !ctrl => {
                            other_text.push(c);
                            ElicitationKeyOutcome::Continue
                        }
                        _ => ElicitationKeyOutcome::Continue,
                    }
                } else {
                    match key.code {
                        KeyCode::Esc => ElicitationKeyOutcome::Resolve(ElicitationDecision::Cancel),
                        KeyCode::Char('d') | KeyCode::Char('D') => {
                            ElicitationKeyOutcome::Resolve(ElicitationDecision::Decline)
                        }
                        KeyCode::Up | KeyCode::Char('k') => {
                            if total_rows > 0 {
                                *cursor = if *cursor == 0 {
                                    total_rows - 1
                                } else {
                                    *cursor - 1
                                };
                            }
                            ElicitationKeyOutcome::Continue
                        }
                        KeyCode::Down | KeyCode::Char('j') => {
                            if total_rows > 0 {
                                *cursor = (*cursor + 1) % total_rows;
                            }
                            ElicitationKeyOutcome::Continue
                        }
                        KeyCode::Char(' ') => {
                            if *cursor < checked.len() {
                                checked[*cursor] = !checked[*cursor];
                            } else if has_other {
                                *editing_other = true;
                            }
                            ElicitationKeyOutcome::Continue
                        }
                        KeyCode::Char('o') | KeyCode::Char('O') if has_other => {
                            *cursor = options.len();
                            *editing_other = true;
                            ElicitationKeyOutcome::Continue
                        }
                        KeyCode::Enter => {
                            if has_other && *cursor == options.len() && other_text.is_empty() {
                                *editing_other = true;
                                return ElicitationKeyOutcome::Continue;
                            }
                            if is_last {
                                ElicitationKeyOutcome::Resolve(ElicitationDecision::Accept {
                                    content: self.build_accept_content(),
                                })
                            } else {
                                self.active_idx += 1;
                                ElicitationKeyOutcome::Continue
                            }
                        }
                        _ => ElicitationKeyOutcome::Continue,
                    }
                }
            }
            ElicitationFieldKind::Bool { value } => match key.code {
                KeyCode::Esc => ElicitationKeyOutcome::Resolve(ElicitationDecision::Cancel),
                KeyCode::Char('d') | KeyCode::Char('D') => {
                    ElicitationKeyOutcome::Resolve(ElicitationDecision::Decline)
                }
                KeyCode::Char(' ') | KeyCode::Left | KeyCode::Right => {
                    *value = !*value;
                    ElicitationKeyOutcome::Continue
                }
                KeyCode::Char('y') | KeyCode::Char('Y') => {
                    *value = true;
                    ElicitationKeyOutcome::Continue
                }
                KeyCode::Char('n') | KeyCode::Char('N') => {
                    *value = false;
                    ElicitationKeyOutcome::Continue
                }
                KeyCode::Enter => {
                    if is_last {
                        ElicitationKeyOutcome::Resolve(ElicitationDecision::Accept {
                            content: self.build_accept_content(),
                        })
                    } else {
                        self.active_idx += 1;
                        ElicitationKeyOutcome::Continue
                    }
                }
                _ => ElicitationKeyOutcome::Continue,
            },
            ElicitationFieldKind::Text { value } => match key.code {
                KeyCode::Esc => ElicitationKeyOutcome::Resolve(ElicitationDecision::Cancel),
                KeyCode::Enter => {
                    if is_last {
                        ElicitationKeyOutcome::Resolve(ElicitationDecision::Accept {
                            content: self.build_accept_content(),
                        })
                    } else {
                        self.active_idx += 1;
                        ElicitationKeyOutcome::Continue
                    }
                }
                KeyCode::Backspace => {
                    value.pop();
                    ElicitationKeyOutcome::Continue
                }
                KeyCode::Char(c) if !ctrl => {
                    value.push(c);
                    ElicitationKeyOutcome::Continue
                }
                _ => ElicitationKeyOutcome::Continue,
            },
        }
    }

    pub(super) fn render(&self, f: &mut RenderTarget<'_>, area: Rect, queue_behind: usize) {
        let queue_tag = if queue_behind > 0 {
            format!(" (+{queue_behind} queued)")
        } else {
            String::new()
        };
        let step_tag = if self.fields.len() > 1 {
            format!(" [{}/{}]", self.active_idx + 1, self.fields.len())
        } else {
            String::new()
        };
        let title = format!(" ◈ Agent Question{step_tag}{queue_tag} ");
        let block = Block::default()
            .borders(Borders::ALL)
            .title(title)
            .border_style(Style::default().fg(Color::Cyan));

        let inner_w = area.width.saturating_sub(4) as usize;
        let mut lines: Vec<Line<'static>> = Vec::new();

        if self.mode == ElicitationMode::Url || self.fields.is_empty() {
            lines.push(Line::from(Span::styled(
                truncate_single_line(&self.message, inner_w),
                Style::default()
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD),
            )));
            if let Some(ref url) = self.url {
                lines.push(Line::from(vec![
                    Span::styled("URL: ", Style::default().fg(Color::DarkGray)),
                    Span::styled(
                        truncate_single_line(url, inner_w.saturating_sub(5)),
                        Style::default()
                            .fg(Color::Cyan)
                            .add_modifier(Modifier::UNDERLINED),
                    ),
                ]));
            }
            lines.push(Line::from(vec![
                Span::styled(
                    "[Enter/y] Accept  ",
                    Style::default()
                        .fg(Color::Green)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled("[d] Decline  ", Style::default().fg(Color::Yellow)),
                Span::styled("[Esc] Cancel", Style::default().fg(Color::DarkGray)),
            ]));
        } else {
            if self.fields.len() > 1 {
                let mut tab_spans: Vec<Span<'static>> = Vec::new();
                for (i, fld) in self.fields.iter().enumerate() {
                    let active = i == self.active_idx;
                    let label = format!(" {} ", truncate_single_line(&fld.title, 20));
                    let style = if active {
                        Style::default()
                            .fg(Color::Black)
                            .bg(Color::Cyan)
                            .add_modifier(Modifier::BOLD)
                    } else {
                        Style::default().fg(Color::DarkGray)
                    };
                    tab_spans.push(Span::styled(label, style));
                    tab_spans.push(Span::raw(" "));
                }
                lines.push(Line::from(tab_spans));
            }

            let field = &self.fields[self.active_idx];
            lines.push(Line::from(Span::styled(
                truncate_single_line(&field.title, inner_w),
                Style::default()
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD),
            )));

            match &field.kind {
                ElicitationFieldKind::SingleChoice {
                    options,
                    selected,
                    other_key,
                    other_text,
                    editing_other,
                } => {
                    for (i, opt) in options.iter().enumerate().take(6) {
                        let is_sel = i == *selected;
                        let bullet = if is_sel { "▸ " } else { "  " };
                        let style = if is_sel {
                            Style::default()
                                .fg(Color::Cyan)
                                .add_modifier(Modifier::BOLD)
                        } else {
                            Style::default().fg(Color::Gray)
                        };
                        lines.push(Line::from(Span::styled(
                            format!(
                                "{bullet}{}. {}",
                                i + 1,
                                truncate_single_line(&opt.label, inner_w.saturating_sub(6))
                            ),
                            style,
                        )));
                    }
                    if other_key.is_some() {
                        let is_sel = *selected == options.len();
                        let bullet = if is_sel { "▸ " } else { "  " };
                        let cursor = if *editing_other { "█" } else { "" };
                        let display = if other_text.is_empty() && !*editing_other {
                            "Other (press `o` or Enter to type custom answer)".to_owned()
                        } else {
                            format!("Other: {other_text}{cursor}")
                        };
                        let style = if *editing_other {
                            Style::default()
                                .fg(Color::Yellow)
                                .add_modifier(Modifier::BOLD)
                        } else if is_sel {
                            Style::default().fg(Color::Cyan)
                        } else {
                            Style::default().fg(Color::DarkGray)
                        };
                        lines.push(Line::from(Span::styled(
                            format!(
                                "{bullet}{}",
                                truncate_single_line(&display, inner_w.saturating_sub(3))
                            ),
                            style,
                        )));
                    }
                }
                ElicitationFieldKind::MultiChoice {
                    options,
                    checked,
                    cursor,
                    other_key,
                    other_text,
                    editing_other,
                } => {
                    for (i, opt) in options.iter().enumerate().take(6) {
                        let is_cur = i == *cursor;
                        let mark = if checked.get(i).copied().unwrap_or(false) {
                            "[x]"
                        } else {
                            "[ ]"
                        };
                        let bullet = if is_cur { "▸ " } else { "  " };
                        let style = if is_cur {
                            Style::default()
                                .fg(Color::Cyan)
                                .add_modifier(Modifier::BOLD)
                        } else {
                            Style::default().fg(Color::Gray)
                        };
                        lines.push(Line::from(Span::styled(
                            format!(
                                "{bullet}{mark} {}",
                                truncate_single_line(&opt.label, inner_w.saturating_sub(8))
                            ),
                            style,
                        )));
                    }
                    if other_key.is_some() {
                        let is_cur = *cursor == options.len();
                        let bullet = if is_cur { "▸ " } else { "  " };
                        let cur = if *editing_other { "█" } else { "" };
                        let display = if other_text.is_empty() && !*editing_other {
                            "Other (press `o` to type custom answer)".to_owned()
                        } else {
                            format!("Other: {other_text}{cur}")
                        };
                        lines.push(Line::from(Span::styled(
                            format!(
                                "{bullet}{}",
                                truncate_single_line(&display, inner_w.saturating_sub(3))
                            ),
                            if *editing_other {
                                Style::default().fg(Color::Yellow)
                            } else {
                                Style::default().fg(Color::DarkGray)
                            },
                        )));
                    }
                }
                ElicitationFieldKind::Bool { value } => {
                    let yes_style = if *value {
                        Style::default()
                            .fg(Color::Green)
                            .add_modifier(Modifier::BOLD)
                    } else {
                        Style::default().fg(Color::DarkGray)
                    };
                    let no_style = if !*value {
                        Style::default()
                            .fg(Color::Yellow)
                            .add_modifier(Modifier::BOLD)
                    } else {
                        Style::default().fg(Color::DarkGray)
                    };
                    lines.push(Line::from(vec![
                        Span::styled(if *value { "▸ [Yes]  " } else { "  Yes    " }, yes_style),
                        Span::styled(if !*value { "▸ [No]" } else { "  No" }, no_style),
                    ]));
                }
                ElicitationFieldKind::Text { value } => {
                    lines.push(Line::from(Span::styled(
                        format!("> {value}█"),
                        Style::default().fg(Color::Yellow),
                    )));
                }
            }

            let submit_hint = if self.active_idx + 1 >= self.fields.len() {
                "[Enter] Submit"
            } else {
                "[Enter] Next"
            };
            let extra_hint = match &field.kind {
                ElicitationFieldKind::MultiChoice { .. } => "[Space] Toggle  ",
                ElicitationFieldKind::SingleChoice { .. } => "[↑/↓/1-9] Pick  ",
                ElicitationFieldKind::Bool { .. } => "[y/n/Space] Toggle  ",
                ElicitationFieldKind::Text { .. } => "Type answer  ",
            };
            let tab_hint = if self.fields.len() > 1 {
                "[Tab] Switch  "
            } else {
                ""
            };
            lines.push(Line::from(vec![
                Span::styled(
                    format!("{submit_hint}  "),
                    Style::default()
                        .fg(Color::Green)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(extra_hint, Style::default().fg(Color::Cyan)),
                Span::styled(tab_hint, Style::default().fg(Color::DarkGray)),
                Span::styled(
                    "[d] Decline  [Esc] Cancel",
                    Style::default().fg(Color::DarkGray),
                ),
            ]));
        }

        f.render_widget(Clear, area);
        f.render_widget(
            Paragraph::new(lines)
                .block(block)
                .wrap(Wrap { trim: false }),
            area,
        );
    }
}

fn question_key_order(key: &str) -> (u8, u64, &str) {
    if let Some(rest) = key.strip_prefix('q')
        && let Ok(n) = rest.parse::<u64>()
    {
        return (0, n, key);
    }
    (1, 0, key)
}

fn parse_choice_options(val: &Value) -> Vec<ChoiceOption> {
    if let Some(one_of) = val.get("oneOf").and_then(Value::as_array) {
        let mut opts = Vec::new();
        for item in one_of {
            let Some(val_str) = item.get("const").and_then(Value::as_str) else {
                continue;
            };
            let label = item
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or(val_str)
                .to_owned();
            opts.push(ChoiceOption {
                value: val_str.to_owned(),
                label,
            });
        }
        if !opts.is_empty() {
            return opts;
        }
    }
    if let Some(enum_arr) = val.get("enum").and_then(Value::as_array) {
        let titles = val.get("enumNames").and_then(Value::as_array);
        return enum_arr
            .iter()
            .enumerate()
            .filter_map(|(i, v)| {
                let s = v.as_str()?.to_owned();
                let label = titles
                    .and_then(|t| t.get(i))
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned)
                    .unwrap_or_else(|| s.clone());
                Some(ChoiceOption { value: s, label })
            })
            .collect();
    }
    Vec::new()
}

fn parse_field_kind(prop: &Value, other_key: Option<String>) -> ElicitationFieldKind {
    let ty = prop.get("type").and_then(Value::as_str).unwrap_or("string");
    if ty == "boolean" {
        let default = prop.get("default").and_then(Value::as_bool).unwrap_or(true);
        return ElicitationFieldKind::Bool { value: default };
    }
    if ty == "array"
        && let Some(items) = prop.get("items")
    {
        let options = parse_choice_options(items);
        if !options.is_empty() {
            let checked = vec![false; options.len()];
            return ElicitationFieldKind::MultiChoice {
                options,
                checked,
                cursor: 0,
                other_key,
                other_text: String::new(),
                editing_other: false,
            };
        }
    }
    let options = parse_choice_options(prop);
    if !options.is_empty() {
        return ElicitationFieldKind::SingleChoice {
            options,
            selected: 0,
            other_key,
            other_text: String::new(),
            editing_other: false,
        };
    }
    let default_text = prop
        .get("default")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    ElicitationFieldKind::Text {
        value: default_text,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_multi_question_ask_question_schema_and_navigates_keys() {
        let summary = ElicitationSummary {
            elicitation_id: "elc-1".into(),
            session_id: "s-1".into(),
            worker_id: "main".into(),
            tool_call_id: Some("tc-1".into()),
            mode: ElicitationMode::Form,
            message: "Clarify requirements".into(),
            url: None,
            requested_schema: Some(json!({
                "type": "object",
                "properties": {
                    "q2": {
                        "type": "string",
                        "title": "2. Output format?",
                        "oneOf": [
                            { "const": "1", "title": "JSON" },
                            { "const": "2", "title": "Markdown" }
                        ]
                    },
                    "q1": {
                        "type": "string",
                        "title": "1. Target language?",
                        "oneOf": [
                            { "const": "1", "title": "Rust (Recommended)" },
                            { "const": "2", "title": "Go" }
                        ]
                    },
                    "q1_other": { "type": "string", "title": "Other" }
                },
                "required": ["q1", "q2"]
            })),
        };

        let mut form = ElicitationFormState::from_summary(&summary);
        // Numeric ordering q1 before q2, with q1_other merged into q1.
        assert_eq!(form.fields.len(), 2);
        assert_eq!(form.fields[0].key, "q1");
        assert_eq!(form.fields[1].key, "q2");

        // Press '1' on q1 -> selects "1" and advances to q2
        let out1 = form.handle_key(KeyEvent::new(KeyCode::Char('1'), KeyModifiers::NONE));
        assert!(matches!(out1, ElicitationKeyOutcome::Continue));
        assert_eq!(form.active_idx, 1);

        // Press '2' on q2 -> selects "2" and submits both answers!
        let out2 = form.handle_key(KeyEvent::new(KeyCode::Char('2'), KeyModifiers::NONE));
        match out2 {
            ElicitationKeyOutcome::Resolve(ElicitationDecision::Accept { content }) => {
                assert_eq!(content.get("q1"), Some(&json!("1")));
                assert_eq!(content.get("q2"), Some(&json!("2")));
            }
            _ => panic!("expected Accept resolution on final question"),
        }
    }
}
