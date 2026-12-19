# Frontend UI Style Guide

Reference for visual tokens, component reuse, interaction patterns, and code hygiene under `desktop/ui/`. Grounded in the existing Tailwind v4 + shadcn-style component base (`desktop/ui/src/tailwind.css`, `components/ui/`, `components/layout/PageShell.tsx`, and `shared.tsx`).

## 1. CSS Layers & Theme Tokens

`desktop/ui/src/tailwind.css` enforces an explicit cascade order:

```css
@layer theme, base, legacy, utilities;
```

- Author new layouts and styles with **Tailwind v4 utility classes** in `utilities` layer so they cleanly override legacy rules.
- Treat `desktop/ui/src/styles.css` as the frozen `legacy` layer; restrict edits there to shell fixes (`.shell`, `.side`, `.topbar`, `.mobile-bottom-nav`, `.slideover-*`) or existing SVG graph rules.
- Use semantic theme tokens so light and dark themes (`html.dark`) adapt automatically. Reserve raw hex values for brand artwork or graph palettes that intentionally ignore theme polarity.

| Role | Preferred Tailwind Utility | CSS Token |
|---|---|---|
| Page background | `bg-background` | `--bg` |
| Sidebar / chrome | `bg-side-bg` | `--side-bg` |
| Primary surface | `bg-card` | `--card` |
| Elevated / subtle surface | `bg-card2` / `bg-muted` | `--card2` |
| Primary / secondary / muted text | `text-ink` / `text-ink2` / `text-subtle` | `--ink` / `--ink2` / `--sub` |
| Hairline / strong border | `border-border` / `border-line-strong` | `--line` / `--line-strong` |
| Primary CTA button | `bg-btn-pri-bg text-btn-pri-ink` | `--btn-pri-bg` / `--btn-pri-ink` |
| Brand accent / soft accent fill | `text-primary` / `bg-accent text-accent-foreground` | `--accent` / `--accent-bg` |
| Status colors | `text-success`, `text-warning`, `text-destructive`, `text-plum` | `--success`, `--amber`, `--danger`, `--plum` |
| Radius | `rounded-lg`, `rounded-md`, `rounded-sm` | `--r` (`8px`), `--r-sm` (`6px`), `4px` |
| Typography | `font-sans` (`13px` base), `font-mono` | Inter / SF Pro / PingFang SC; JetBrains Mono / SF Mono |

## 2. Component Reuse Hierarchy

Reach for existing primitives before authoring custom markup, and compose class overrides with `cn()` from `@/lib/utils`.

### Layout Primitives (`@/components/layout/PageShell`)

- `PageToolbar` — sticky/inline action header inside a feature view
- `SegmentedTabs` (`SegmentedTabOption`) — compact view/filter switchers
- `SplitWorkbench` — master-detail dual-pane workspace
- `FlushRow` — hairline-separated list row
- `MetricStrip` (`MetricItem`) — compact KPI summary strip
- `SectionBlock` — titled card/section container
- `SettingRow` — label/description + right-aligned control row inside Settings

### UI Primitives (`@/components/ui/*`)

- `Button` (`buttonVariants`) — variants: `default`, `secondary`, `outline`, `ghost`, `destructive`, `link`; sizes: `default`, `sm`, `xs`, `lg`, `icon`, `icon-sm`
- `Badge` (`badgeVariants`) — compact status and metadata chips
- `InlineAlert` — inline info, warning, and error banners
- `Dialog` — modal confirmation and focused input dialogs
- `Input`, `Textarea`, `Skeleton`, `Separator` — form controls, loading skeletons, and dividers
- `Progress` — deterministic progress bars
- `Switch`, `Checkbox` — boolean toggles and selections
- `Tooltip` (`TooltipProvider`, `TooltipTrigger`, `TooltipContent`) — supplemental hover/focus labels

### Shared Hooks & Overlays (`desktop/ui/src/shared.tsx`)

- `useApi<T>(path)` — GET data hook with built-in stale-request guard across fast tab switches
- `States` — unified four-state wrapper (`loading`, `err`, `empty`, `children`)
- `SlideOver` — right-side detail drawer (`role="dialog"`, Esc close, body scroll lock)
- `Clamp` — safe text truncation with `[overflow-wrap:anywhere]`
- `useArm(timeout)` — two-step arm-then-confirm state for destructive buttons

### Icons

- Import standard UI icons from `lucide-react` (size via Tailwind `size-3.5` / `size-4`).
- Keep Shutong brand marks and client badges in `desktop/ui/src/icons.tsx`.

## 3. Interaction, Accessibility & Multi-Platform Shells

- **Destructive actions**: Use `useArm()` (two-step button confirmation) or `Dialog` with an explicit confirm button. Native `window.confirm` and `window.alert` are unsupported in Tauri WKWebView (they silently return `false`).
- **Forms & first-launch UX**: Track dirty state and populate sensible defaults so untouched forms avoid submitting empty payloads to backend write endpoints. Surface inline errors via `InlineAlert`.
- **Focus & motion**: Preserve `:focus-visible` outlines on interactive controls, provide `aria-label` on icon-only buttons, and rely on CSS/Tailwind transitions that honor `prefers-reduced-motion: reduce`.
- **Responsive layout**: Keep feature views usable at `<= 850px` where `.shell` switches to the sticky top bar and `.mobile-bottom-nav` (with `env(safe-area-inset-bottom)` safe-area padding). Avoid fixed wide containers without `min-w-0` / overflow handling.
- **Desktop vs. browser/remote/Android**: Keep macOS overlay titlebar drag zones on `data-tauri-drag-region`. Gate desktop-only Tauri IPC calls behind runtime availability checks and render a clear read-only fallback when running in a standard browser, `/remote` origin, or Android shell.

## 4. Code Structure & i18n Hygiene

- Place feature views under `desktop/ui/src/features/<feature>/<Feature>Page.tsx`. Keep pure helpers, formatters, and shared types in sibling `.ts` files to satisfy `react/only-export-components`.
- Keep `desktop/ui/src/features/*` and `desktop/ui/src/shared/*` free of imports from `desktop/ui/src/workspace.tsx` (Round 1 compatibility barrel).
- Use `import type` / `export type` for type-only imports (`verbatimModuleSyntax`).
- Extract every user-facing string into both `desktop/ui/src/i18n/locales/en.ts` and `desktop/ui/src/i18n/locales/zh-CN.ts` with matching keys and `{var}` placeholders. Keep all other files under `desktop/ui/src/` free of unextracted CJK literals (`npm test` enforces parity and scans for leaks).
- Keep `desktop/ui/` lint error-free via `npm run lint` (`oxlint`: `react/rules-of-hooks` is an error; `react/only-export-components` is a warning).

## 5. Verification

Run the checks from [CONTRIBUTING.md](https://github.com/AnamnesAI/shutong/blob/main/CONTRIBUTING.md#shortest-path-add-a-ui-page) before opening a PR (`npx --no-install tsc -b && npm run lint && npm run build && npm test`).
