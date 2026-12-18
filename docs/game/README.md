# Game reference

Notes on the game itself, build 1.0.2.1 (`b99f876b`), for people who work on the client or write resources that use game data. Each fact says how it was found.

| Page | What it covers |
| --- | --- |
| [Engine facts](engine-facts.md) | Entity handles and pools, world props, model infos and keys, ped drawn flags, jump state, the last-damage record, blip names, screen effects |
| [Natives](natives.md) | How the script VM calls a native, the call context, handler blocks and the handlers named so far |
| [Vehicles](vehicles.md) | 328 vehicle models with model keys and display names |
| [Weapons](weapons.md) | Weapon specs with hashes, display names, groups and damage, plus the damage causes |

Other game data already in the repository:

| Data | Where |
| --- | --- |
| Ped models (2176 that load as the player, with groups, gender and outfit counts) | `crates/americasm-proto/src/ped_catalog/table.rs` |
| Weapon items by group, GTA V aliases, handheld items | `crates/americasm-proto/src/game_weapons.rs` |
| MetaPed wardrobe items (4403) and categories, counted in [Creator catalog](CREATOR_CATALOG.md) | `crates/americasm-client-asi/src/metaped_wardrobe.rs`, `wardrobe_full.rs` |
| Model key and joaat formulas, MetaPed equip pipeline | [RAGE9 spec](../kerosene_rage9_spec.md) |
| Byte patterns for every engine function the client uses | [americasm-signatures.toml](../../americasm-signatures.toml), see [Host integration](../HOST_INTEGRATION.md) |

Blip icons are styles named `BLIP_STYLE_*` (joaat), looked up by hash at run time; about 150 names are known from the game's text (see [blip styles](engine-facts.md#blip-styles-and-setters)). There is no colour id table: blip colours are RGBA words in the blip. The HUD colour table (`data/ui/loose/main_colortable`) holds hash and RGBA pairs, but the names of those hashes aren't known yet.
