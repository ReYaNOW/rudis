# Bundled font files

Files are embedded into `rudis-text` with `include_bytes!` and never read from
disk at runtime. Licences ship next to them (SIL Open Font License 1.1).

| File | Face | sha256 |
|------|------|--------|
| `Inter-Regular.otf` | `Face::Sans`, italic (synthetic slant) | `a7e791e8f5a0fb02b65663f7fca73e1d1ca9543f772ad480cbd76f4e3fe3f8cc` |
| `Inter-SemiBold.otf` | `Face::SansBold`, italic (synthetic slant) | `8c1990b6012254ea2b487161697d107357dd0ee55811cfd91c8c11227bbef457` |
| `JetBrainsMono-Regular.ttf` | `Face::Mono`, italic (synthetic slant) | `a0bf60ef0f83c5ed4d7a75d45838548b1f6873372dfac88f71804491898d138f` |

Only upright files are bundled: italic uses a synthetic slant
(`SYNTH_ITALIC_DEGREES`).
