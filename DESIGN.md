# Resonate Studio (`resonate`) — Design Specification

> **Upstream Constitution:** [cquifw DESIGN.md](../cquifw/DESIGN.md)
> **Stack:** `iced` 0.14 · `cquifw` · D-Bus Client (`ResonateStudio` in `src/gui_main.rs`)

`resonate` implements the `cquifw` Apple HIG-inspired design system for its desktop headphone studio (`880×640px`, `min_size: 680×500px`), spanning `Page::{Dashboard, Equalizer, Multipoint, Settings, Diagnostics}`.

---

## 1. Architecture & `iced` Native Guardrails

- **Primitives First:** Use `iced::widget` (`button`, `slider`, `pick_list`, `scrollable`, `rule`, `tooltip`) styled via `cquifw::theme::style` and `cquifw::widgets` (`card`, `segmented_bar`, `setting_tile`, `battery_badge`, `status_pill`, `empty_state`).
- **Custom Canvas Scope:** `EqCanvas` (`src/gui/eq_canvas.rs`) is an intentional exception to the "no custom canvas" rule because a 5-band interactive parametric/graphic EQ curve has no native `iced` equivalent. All surrounding preset selectors (`pick_list`), gain readouts, and reset controls must remain standard `iced`/`cquifw` widgets.
- **State Modeling:** Model D-Bus connection, device telemetry, multipoint list, and systemd service status using mutually exclusive enums (`LoadState<ResonateStatusDto>`, `LoadState<Vec<PairedDeviceDto>>`, `ServiceState { Unknown, Active, Inactive, Error(String) }`). Every page must render **Empty**, **Loading**, and **Error** views when the daemon is offline or no headphones are connected.

---

## 2. Theme & Token Integration

- **Hierarchical Theming:** Initialize `Theme::new("resonate")` and subscribe to `cquifw::theme::theme_subscription("resonate")` for live `~/.config/resonate/config.toml` and `~/.config/cquifw/theme.toml` hot-reloading.
- **5-Tier Surface Ladder:**
  - **Tier 0 (`bg_main`):** Active page content canvas.
  - **Tier 1 (`bg_sidebar`):** Persistent left navigation rail (`Page` switcher) separated by a `1px` vertical `cquifw::style::divider`.
  - **Tier 2 (`bg_card`):** Telemetry cards (Left/Right/Case battery), ANC `segmented_bar` container, `GroupedSection` settings, and `EqCanvas` host card (`RADIUS_MD = 12px`, `1px` `border_subtle`). Never nest more than 2 bordered cards deep.
  - **Tier 3 (`bg_tile` / `bg_input`):** EQ band readout pills, multipoint device slots, preset `pick_list` triggers (`RADIUS_SM = 8px`).
  - **Tier 4 (`bg_applet`):** Preset `pick_list` menus, confirmation dialogs (`dialog_frame`), and toast notifications (`RADIUS_MD`/`RADIUS_LG`, diffused shadow).

---

## 3. Spatial Geometry, Sizing & Controls

- **Spacing (8pt Grid):**
  - `4px`: Icon-to-label pairs, battery glyph-to-percentage spacing.
  - `8px`: Segmented bar internal gap, sidebar nav item spacing.
  - `12px`: Setting row spacing, multipoint device card spacing.
  - `16px`: Card internal padding, EQ control bar spacing.
  - `24–32px`: Separation between Dashboard telemetry, ANC mode, and Quick Controls sections.
- **Concentric Radii:**
  - `RADIUS_MD (12px)` on `card`, `GroupedSection`, and `segmented_bar` outer track; `RADIUS_SM (8px)` on inner segment buttons and `pick_list` triggers; `RADIUS_XS (6px)` on `battery_badge` and `status_pill`.
- **Control Heights:**
  - `28px` (`Compact`): Diagnostic log filter buttons, multipoint disconnect/switch actions.
  - `32px` (`Default`): ANC `segmented_bar`, EQ preset `pick_list`, `setting_tile` toggles (`AutoPause`, `ConversationAwareness`, `OneBudAnc`, `WearSensor`).
- **Action Hierarchy:** At most **1 Primary Accent CTA** per page (e.g., `Apply EQ` / `Start Daemon` when stopped). Destructive actions (`Reset EQ`, `Forget Multipoint Slot`) are separated by `>= 16px` or a divider.

---

## 4. Responsive Layout & Scrolling

- **Breakpoints:**
  - `>= 1024px`: Persistent left sidebar (`220px`) + multi-column Dashboard cards + optional inspector.
  - `720px – 1023px` (Default `880×640px`): Compact/standard left sidebar + single/two-column workspace.
  - `< 720px` (near `min_size: 680×500px`): Collapse sidebar to `64px` icon rail or drawer; stack Dashboard battery cards vertically.
- **Scroll Discipline:** Pin the left navigation sidebar and page header; scroll only the active page body (`Dashboard`, `Multipoint`, `Settings`, `Diagnostics` log stream) with `8–12px` scrollbar gutter and a `1px` top hairline on scroll.

---

## 5. Typography, Accessibility & Ergonomics

- **Tabular Numerals:** Required on all battery percentages, EQ dB gain values (`MIN_GAIN_DB..MAX_GAIN_DB`), `BAND_FREQUENCIES` labels, and `Diagnostics` `HH:MM:SS` timestamps (`mono` `12.5px`).
- **WCAG 2.2 AA & Contrast:** Status indicators (`service_active`, connection state, battery low warnings) must pair color with text/icon labels—never color alone.
- **Keyboard & Motion:** Full `Tab` / `Shift+Tab` focus traversal with `2px` focus rings, `Arrow` navigation in `pick_list` and `segmented_bar`, `Esc` to dismiss overlays, and respect `reduced_motion` for any toast/modal transitions.
