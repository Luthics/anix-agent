//! Anix Live UI v3 automatic protocol specification injection and replay sanitization.
//!
//! When a human user enables Visual UI in the WebUI, the daemon silently prepends
//! [`ANIX_UI_SPEC_PROMPT`] **once per root human session** to the model-bound payload
//! (never to the displayed chat bubble, never to automated subagents/workflows).
//! On session reload / WAL replay / ACP `session/load`, [`strip_anix_ui_spec_prefix`]
//! removes the wrapper so chat history stays spotless across all backends.

/// Current Live UI protocol specification version injected into human root sessions.
pub const ANIX_UI_SPEC_VERSION: u8 = 3;

const SPEC_OPEN_PREFIX: &str = "<anix-ui-spec";
const SPEC_CLOSE_TAG: &str = "</anix-ui-spec>";

/// Compact Live UI v3 DSL instructions injected once on the first enabled human turn.
pub const ANIX_UI_SPEC_PROMPT: &str = r##"<anix-ui-spec v="3">
You may optionally render native interactive UI blocks inline inside your reply using `:::ui` ... `:::` fences (never raw HTML, CSS `<style>`, or `<script>`).

When to use `:::ui`:
- Use ONLY when visual layout, physical/technical diagrams, or live interactivity genuinely helps (calculators/simulators with sliders, physical layouts/product consoles/floorplans/optics/lighting diagrams, multi-option comparisons, interactive checklists, charts/tables, tabbed explainers).
- For simple chat, brief answers, pure code snippets, or straightforward prose, reply in normal Markdown without `:::ui`.
- Keep visual composition clean and restrained: for physical/object explainers, pair one detailed interactive `Svg(...)` with a concise contextual card instead of cluttering with extra KPI boxes.

DSL syntax (line-oriented, streaming-friendly — define `root` first so layout renders immediately while children stream):
- Reactive state & derived formulas: `$loan = 500000`, `$angle = 45`, `$lx = round(240 + 110 * cosd($angle), 1)`
- Expressions support `+ - * / % ^`, comparisons (`== != < <= > >=`), `&& || !`, `cond ? a : b`, `$var`, `$arr[i]`, string interpolation `"{$var}"` / `"¥{fmt($monthly)}"`, constant `PI`, and pure functions `round, floor, ceil, abs, min, max, clamp, pow, sqrt, hypot, lerp, sum, avg, count, len, fmt, pct, range, sin, cos, tan, sind, cosd, tand, asin, acos, atan, atan2, rad, deg`.
- Components (positional or `key=value` args; forward references allowed):
  - Layout & Control: `Stack([a, b], gap="sm|md|lg")`, `Row([a, b], wrap=true, align="start|center|stretch")`, `Grid([a, b, c], cols=3)`, `Card(title="...", subtitle="...", badge="...", body=[...], tone="default|accent|success|warn|danger")`, `Tabs([Tab("Label", [a]), ...])`, `If(cond, thenNode, elseNode)`, `For(items, "item", bodyNode)`, `Divider()`
  - Display: `Heading("...", level=2)`, `Text("...", muted=false)`, `Callout("Title", "Body", tone="info|success|warn|danger")`, `Badge("...", tone="neutral|accent|success|warn|danger")`, `Metric("Label", "Value", delta="+5%", tone="accent")`, `Progress("Label", value=$v, max=100, display="{$v}%", tone="accent")`
  - Data: `Table(columns=["Col1", "Col2"], rows=[["A", "1"], ["B", "2"]], sortable=true, searchable=false)`, `Chart(type="bar|line|area|pie", title="...", labels=["A","B"], series=[{name: "S1", data: [10, 20]}], unit="¥")`
  - Declarative Interactive SVG (preferred for rich physical objects, consoles, lighting rigs, floorplans, optical/mechanical diagrams):
    `Svg(`<svg viewBox="0 0 400 320">...</svg>`, bg="dots|dark|default|transparent", bare=false, maxWidth=460)`
    Use backtick strings for multiline `<svg>`. Supports `<defs>`, `<linearGradient>`, `<radialGradient>`, `<filter>` (`<feDropShadow>`, `<feGaussianBlur>`), `<clipPath>`, `<mask>`, `<path>`, `<rect>`, `<circle>`, `<ellipse>`, `<polygon>`, `<line>`, `<text>`, `<g>`, `<use href="#local">` (scripts/events/foreignObject/external URLs are stripped).
    Bind reactivity directly inside SVG attributes via `{$var}` interpolation (e.g. `fill="{$active ? '#f59e0b' : '#334155'}"`, `transform="translate({$x}, {$y})"`) and add clickable regions via `data-set="focus=wing; wing=toggle"` and hover labels via `data-tip="..."`.
  - Parametric Scene (optional shorthand for simple geometric diagrams): `Scene(width=480, height=280, grid=true, elements=[Group, Rect, Circle, Ellipse, Line, Polygon, Polyline, Arc, Path, Label, Pin])`
  - Interactive Controls: `Slider("Label", bind=$v, min=0, max=100, step=1, unit="%")`, `Input("Label", bind=$s, placeholder="...", type="text|number")`, `Toggle("Label", bind=$b)`, `Select("Label", bind=$opt, options=["A", "B"])`, `Checklist("Title", items=[{label: "Task", done: false, note: "..."}])`, `Button("Label", action="set|reset|copy|reply", target=$v, value=0, updates={...}, text="...")`

Example:
:::ui
$price = 300
$qty = 2
$total = $price * $qty
root = Card(title="Quick Budget", body=[ctrl, stats])
ctrl = Row([Slider("Unit Price", bind=$price, min=50, max=1000, step=50, unit="$"), Slider("Qty", bind=$qty, min=1, max=10, step=1)])
stats = Grid([Metric("Total", "${fmt($total)}", tone="accent"), Metric("Per Item", "${fmt($price)}")], cols=2)
:::
</anix-ui-spec>"##;

/// One-line override sent once when the user disables Visual UI on an already-injected session.
pub const ANIX_UI_DISABLE_PROMPT: &str = "<anix-ui-spec v=\"0\">Visual UI is now disabled by the user. Respond in plain Markdown only and do not emit `:::ui` blocks.</anix-ui-spec>";

/// Conditionally prepend the Live UI protocol block (or disable notice) to a model-bound prompt.
///
/// Returns `(new_payload, new_spec_version)`.
pub fn wrap_visual_ui_prompt(
    payload: &str,
    visual_ui: Option<bool>,
    current_spec_version: u8,
) -> (String, u8) {
    match visual_ui {
        Some(true) if current_spec_version < ANIX_UI_SPEC_VERSION => (
            format!("{ANIX_UI_SPEC_PROMPT}\n\n{payload}"),
            ANIX_UI_SPEC_VERSION,
        ),
        Some(false) if current_spec_version != 0 => {
            (format!("{ANIX_UI_DISABLE_PROMPT}\n\n{payload}"), 0)
        }
        _ => (payload.to_owned(), current_spec_version),
    }
}

/// Strip any leading `<anix-ui-spec ...>...</anix-ui-spec>` blocks injected by the daemon so
/// replayed user messages and session titles match the original human prompt verbatim.
pub fn strip_anix_ui_spec_prefix(input: &str) -> String {
    let mut rest = input;
    let mut stripped = false;
    loop {
        let trimmed = rest.trim_start();
        if !trimmed.starts_with(SPEC_OPEN_PREFIX) {
            break;
        }
        let after_prefix = &trimmed[SPEC_OPEN_PREFIX.len()..];
        let next_ok = after_prefix
            .chars()
            .next()
            .is_some_and(|c| c == '>' || c.is_ascii_whitespace());
        if !next_ok {
            break;
        }
        let Some(open_end) = trimmed.find('>') else {
            break;
        };
        let after_open = &trimmed[open_end + 1..];
        let Some(close_pos) = after_open.find(SPEC_CLOSE_TAG) else {
            break;
        };
        rest = &after_open[close_pos + SPEC_CLOSE_TAG.len()..];
        rest = rest.trim_start_matches(['\r', '\n']);
        stripped = true;
    }
    if stripped {
        rest.to_owned()
    } else {
        input.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrap_injects_once_then_noops_and_handles_toggle_off_on() {
        let (p1, v1) = wrap_visual_ui_prompt("Compare Tokyo vs Osaka", Some(true), 0);
        assert_eq!(v1, ANIX_UI_SPEC_VERSION);
        assert!(p1.starts_with("<anix-ui-spec v=\"3\">"));
        assert!(p1.ends_with("\n\nCompare Tokyo vs Osaka"));

        // Older v1/v2 sessions automatically upgrade once to v3.
        let (p_up, v_up) = wrap_visual_ui_prompt("Draw 718 console", Some(true), 2);
        assert_eq!(v_up, ANIX_UI_SPEC_VERSION);
        assert!(p_up.starts_with("<anix-ui-spec v=\"3\">"));

        // Second turn with Visual UI still enabled is a zero-overhead no-op.
        let (p2, v2) = wrap_visual_ui_prompt("What about Kyoto?", Some(true), v1);
        assert_eq!(v2, ANIX_UI_SPEC_VERSION);
        assert_eq!(p2, "What about Kyoto?");

        // Turning Visual UI off emits one-line disable override and resets version to 0.
        let (p3, v3) = wrap_visual_ui_prompt("Just plain text please", Some(false), v2);
        assert_eq!(v3, 0);
        assert!(p3.starts_with("<anix-ui-spec v=\"0\">"));
        assert!(p3.ends_with("\n\nJust plain text please"));

        // Subsequent turn with Visual UI off is a no-op.
        let (p4, v4) = wrap_visual_ui_prompt("Next question", Some(false), v3);
        assert_eq!(v4, 0);
        assert_eq!(p4, "Next question");

        // Re-enabling injects current version again.
        let (p5, v5) = wrap_visual_ui_prompt("Show a mortgage calculator", Some(true), v4);
        assert_eq!(v5, ANIX_UI_SPEC_VERSION);
        assert!(p5.starts_with("<anix-ui-spec v=\"3\">"));

        // Unspecified (`None`, e.g. CLI/TUI) never alters version or payload.
        let (p6, v6) = wrap_visual_ui_prompt("CLI follow-up", None, v5);
        assert_eq!(v6, ANIX_UI_SPEC_VERSION);
        assert_eq!(p6, "CLI follow-up");
    }

    #[test]
    fn strip_removes_leading_spec_blocks_and_preserves_normal_text() {
        let (wrapped, _) = wrap_visual_ui_prompt("Help me plan a 5-day trip", Some(true), 0);
        assert_eq!(
            strip_anix_ui_spec_prefix(&wrapped),
            "Help me plan a 5-day trip"
        );

        let (disabled, _) = wrap_visual_ui_prompt("Plain reply", Some(false), 1);
        assert_eq!(strip_anix_ui_spec_prefix(&disabled), "Plain reply");

        // Plain user text untouched (even if it mentions the tag mid-sentence).
        let mid = "Tell me about <anix-ui-spec v=\"3\">foo</anix-ui-spec> tags";
        assert_eq!(strip_anix_ui_spec_prefix(mid), mid);

        // Multiple stacked prefixes (defensive) are all stripped cleanly.
        let stacked = format!("{ANIX_UI_DISABLE_PROMPT}\n\n{wrapped}");
        assert_eq!(
            strip_anix_ui_spec_prefix(&stacked),
            "Help me plan a 5-day trip"
        );
    }
}
