# Creator catalog

What the character Creator can put on a player body, how many pieces exist per category and body, and the body shape controls the engine has. Game build 1.0.2.1. The Creator uses the two freemode player bases (`RP_PED_PRESETS`); "Men" and "Women" below mean the male and female base.

Sources, in order of trust:

1. **Repo**: the tables the client is built from (`WARDROBE_CATALOG` in `metaped_wardrobe.rs`, `FULL_WARDROBE` in `wardrobe_full.rs`, `PARTS` in `metaped_wardrobe/body_parts.rs`). Counted from the source.
2. **Live**: read from a running client (see [How to recount](#how-to-recount)).
3. **Kerosene** (MIT): the game's own catalog decoded by the Kerosene project (`src/wardrobe_catalog.inc`, `research/wardrobe/`, `src/bodyshape.cpp`, `tools/re/wardrobe_audit/metaped_drawables.json`). Used where the repo has no table yet.

## What the Creator offers today

Counted from the repo tables: 4,403 rows (141 curated, then 4,262 generated), no duplicate hashes. "Any" pieces show on both bodies. The Creator's arrows step over the 7 pieces in `NEVER_SHOWS` (5 men's, 2 women's) that the full sweep of 2026-12-11 saw never drawn; they keep their place in the list because looks are saved as list positions.

| Creator slot | Sub-category | Men | Women | Any |
| --- | --- | ---: | ---: | ---: |
| Hair | Hairstyles | 13 | 16 | |
| Hair colour | Hair Color | | | 16 |
| Facial hair | Facial Hair | 16 | | |
| Eyebrows | Eyebrows | 8 | 8 | |
| Top | T-Shirts & Tops | 562 | 516 | |
| Top | Shirts | 152 | 85 | |
| Top | Jackets & Coats | 119 | 108 | |
| Top | Sweatshirts | 66 | 40 | |
| Top | Hoodies | 46 | 43 | |
| Top | Vests & Gilets | 3 | | |
| Pants | Pants | 178 | 201 | |
| Pants | Shorts | 174 | 122 | |
| Pants | Skirts | | 57 | |
| Pants | Leggings | | 2 | |
| Shoes | Shoes | 451 | 433 | |
| Accessory | Hats & Caps | 201 | 186 | |
| Accessory | Glasses | 168 | 165 | |
| Accessory | Watches | 43 | 42 | |
| Accessory | Bracelets | 21 | 26 | |
| Accessory | Necklaces & Chains | 14 | 26 | |
| Accessory | Earrings & Piercings | 13 | 38 | |
| Accessory | Headphones & Earbuds | 13 | 12 | |

Left out on purpose (see the header of `wardrobe_full.rs`): swimwear, underwear, dresses and coveralls. The game has no belt or scarf category.

## The game's full catalog

The game's own catalog has 6,311 pieces (Kerosene `wardrobe_catalog.inc`, build 1.0.2.1). Rows marked **not in Creator** are pieces the Creator could offer later.

### Hair and body

| Category | Men | Women | Any | In Creator |
| --- | ---: | ---: | ---: | --- |
| Hairstyles | 130 | 101 | 1 | 13 / 16 of them |
| Hair Color | | | 79 | 16 of them |
| Facial Hair | 43 | | | 16 of them |
| Facial Hair & Brow Color | 45 | | | not in Creator |
| Eyebrows | | | 5 | 8 / 8 (curated list) |
| Chest Hair | 2 | | | not in Creator |
| Makeup | | 69 | | not in Creator |
| Nails | | 111 | | not in Creator |
| Tattoos | 392 | 380 | 56 | not in Creator |
| Grills | 5 | 5 | | not in Creator |
| Piercings & Earrings | 13 | 38 | | yes (Accessory) |

### Clothing not in the Creator

| Category | Men | Women | Any |
| --- | ---: | ---: | ---: |
| Masks | 52 | 56 | |
| Helmets | 23 | 23 | |
| Bras & Bikini Tops | 3 | 120 | |
| Dresses & Jumpsuits | | 83 | |
| Bodysuits & Swimsuits | | 57 | |
| Bikini Bottoms & Leggings | 3 | 41 | |
| Leggings (catalog total; 2 in Creator) | 5 | 27 | |
| Body Armor | 9 | 5 | |
| Coveralls & Unitards | 2 | 8 | |
| Rings | 4 | 2 | |
| Socks | 2 | 1 | |
| Gloves | 1 | 1 | |
| Bags | | | 2 |
| Outfits & Uniforms | 1 | 2 | 15 |
| Other | 1 | 1 | 2 |

The clothing categories the Creator already has match the catalog within a few pieces (Pants 196 / 186 in the catalog against 178 / 201 in the Creator, Sweatshirts 69 / 40 against 66 / 40, Hats 202 / 186 against 201 / 186), because the generator moved a few pieces between sub-categories and left out the never-drawn ones.

### Base-look parts (heads, eyes, teeth, skin)

These are not catalog pieces: they are parts of the base look the body model brings, so no shop sells them and the catalog has no rows for them. Their MetaPed categories (joaat of the name, from the 241-entry category table in `settings.zmt`):

| Category | Hash | Notes |
| --- | --- | --- |
| heads | `0x378AD10C` | Body layer: never remove |
| eyes | `0xEA24B45E` | Body layer: never remove |
| teeth | `0x96EDAE5C` | Body layer: never remove |
| skintone | `0x2B7F9BC8` | Body layer: never remove |
| eyelashes / lashes | `0xDE72533B` / `0x83A664E7` | |
| brows / browscolor | `0x7C50AD43` / `0xBC5D1108` | |
| haircolor | `0x83BC550A` | |
| makeuplipstick, makeupeyeshadow, makeupeyeliner | `0x9F7CE58F`, `0x8CBFFD53`, `0x424F80A0` | |
| fingernails | `0xB7F3ECA1` | |
| beard | `0x44D2709F` | Equip works, but on its own the mesh floats: the beard is bound to the head piece |
| basetops, basebottoms, bodyuppers, bodylowers, fullbody | `0x34596CE1`, `0x4E347DC1`, `0x3817131D`, `0x44925BFD`, `0xAC82AD6B` | Body layers: never remove |

Drawable families the game ships for the regular bodies (`mr1` men, `fr1` women; from `metaped_drawables.json`, character-specific `cs_*`, `u_*`, `player_story*` and `sc_*` families left out). A family can have several pieces:

| Part | Men (mr1) | Women (fr1) |
| --- | ---: | ---: |
| Eyes (`eyesgeneric`) | 1 | 1 |
| Eye caps (`eyecapsgeneric`) | 1 | 1 |
| Teeth (`teethmodular`) | 1 | 1 |
| Grills (`teethaccsgrills`) | 3 | 1 |
| Brows (`browsangle`, `browsflat`, `browsround`) | 8 | 11 |
| Lashes (`lashescat`, `lashesdoll`, `lashesnatural`, `lashesopen`) | 4 | 18 |
| Fingernails (`fingernailsbeauty`, `fingernailsnatural`) | 1 | 5 |
| Beards (`beard*`, `mustache*`, `stubbleregular`) | 88 | |
| Hair (`hair*`, accessories and caps excluded) | 210 | 253 |
| Body hair (chest, armpits, legs, body, genitals) | 25 | 4 |

There is one generic eye and one generic teeth model per body: eye colour and skin tone are tints and textures of those parts, not separate pieces. Head shapes come from the base model's look, not from a catalog.

**Live count pending:** how many head looks, skin tones and eye colours the two player bases offer. That needs the base look read from a running client; it was not done for this page.

## Body shape controls

The body shape store has 36 controls (type `0x2DEEFADD`). Each has a "more" input and, for most, a "less" input; the engine adds the pair to the character's own value. The client writes them with `body_set_control_param(store, id, value)` and clamps every value to `[-0.5, 1.5]`. Names and groups from Kerosene `bodyshape.cpp`; the ids the client already uses are confirmed live by the Creator.

Kind: **shape** = a proportion control; **fat** and **muscle** = moved by the overall body fat and body muscle rows in Kerosene.

| # | Control | Group | More | Less | Kind | In Creator |
| ---: | --- | --- | --- | --- | --- | --- |
| 1 | Chest Fat | Chest | `0xFBC18785` | `0x47164EB7` | fat | via legacy chest slider |
| 2 | Chest Muscle | Chest | `0xF8CA1901` | | muscle | part 0 "Chest muscle" |
| 3 | Breast Size | Chest | `0x377B0101` | `0x48F90678` | shape | no |
| 4 | Breast Height | Chest | `0xF9BC636E` | `0x12B6DD5F` | shape | no |
| 5 | Breast Spacing | Chest | `0xB3E7142F` | `0x36C800C8` | shape | no |
| 6 | Breast Roundness | Chest | `0x8A7D0C78` | `0xB2EFCB7F` | shape | no |
| 7 | Cleavage | Chest | `0xF9DC7B4C` | `0xC7717EDF` | shape | no |
| 8 | Chest Height | Chest | `0xA064C82B` | `0x9B89A2B0` | shape | no |
| 9 | Belly Fat | Belly & Waist | `0xEFC858C0` | `0x74A5940E` | fat | via legacy belly slider |
| 10 | Belly Muscle | Belly & Waist | `0x860A629A` | | muscle | part 1 "Core" |
| 11 | Belly Roundness | Belly & Waist | `0xA1AEDE2A` | | shape | no |
| 12 | Love Handles | Belly & Waist | `0xB0C81E7F` | `0x9FFEC641` | fat | no |
| 13 | Love Handles Muscle | Belly & Waist | `0x3F088CD7` | | muscle | no |
| 14 | Hip Fat | Hips & Butt | `0x0978BF99` | `0x596B89F1` | fat | part 5 "Hip size" |
| 15 | Hip Muscle | Hips & Butt | `0xFC1AAED3` | | muscle | no |
| 16 | Hip Width | Hips & Butt | `0x6C83D62B` | | shape | part 6 "Hip width" |
| 17 | Hip Height | Hips & Butt | `0xA64A2B22` | `0xEE16A69C` | shape | no |
| 18 | Butt Fat | Hips & Butt | `0xB65F7951` | `0x1D70BFC2` | fat | no |
| 19 | Butt Muscle | Hips & Butt | `0x2267FEEB` | | muscle | no |
| 20 | Butt Size | Hips & Butt | `0x5A502AE2` | | shape | part 7 "Seat" |
| 21 | Thigh Fat | Legs | `0x525A6395` | `0x7636CA63` | fat | part 8 "Thigh size" |
| 22 | Thigh Muscle | Legs | `0x9E37DC2E` | | muscle | part 9 "Thigh muscle" |
| 23 | Calf Fat | Legs | `0x4C92B04A` | `0xB3925C52` | fat | no |
| 24 | Calf Muscle | Legs | `0x798AA11F` | | muscle | no |
| 25 | Shoulder Fat | Arms & Shoulders | `0x6D8264CA` | `0xFB039566` | fat | no |
| 26 | Shoulder Muscle | Arms & Shoulders | `0xAB82DA7B` | | muscle | part 4 "Shoulders" |
| 27 | Upper Arm Fat | Arms & Shoulders | `0xC8A41369` | `0x5A7029E5` | fat | no |
| 28 | Upper Arm Muscle | Arms & Shoulders | `0x37657A6B` | | muscle | no |
| 29 | Biceps | Arms & Shoulders | `0xC0FD5915` | | muscle | part 2 "Biceps" |
| 30 | Triceps | Arms & Shoulders | `0xA981E727` | | muscle | no |
| 31 | Forearm Fat | Arms & Shoulders | `0x7E5F130B` | `0x49C5AC98` | fat | no |
| 32 | Forearm Muscle | Arms & Shoulders | `0x33C4E1EA` | | muscle | no |
| 33 | Back Fat | Back & Neck | `0x722B3991` | `0xE79422CF` | fat | no |
| 34 | Back Muscle | Back & Neck | `0x083E8443` | | muscle | part 3 "Back" |
| 35 | Neck Fat | Back & Neck | `0x334633C1` | `0xEFC4DBFF` | fat | no |
| 36 | Neck Muscle | Back & Neck | `0x97D111CF` | | muscle | no |

The Creator's 10 parts (`PARTS` in `body_parts.rs`) keep their indices across releases: looks are saved and sent as index and value. A new control must get a new index at the end, never reuse one.

### Controls that stay hidden

| Control | Id | Why |
| --- | --- | --- |
| Age | `0x976BDCAB` | Never exposed: no child-like characters |
| Head size | `0x9C978205` | Held at `0.0` (`PLAYER_HEAD_SCALE`) on every spawn; never a Creator slider |
| Head size with neck | `0x5EBEBBE7` | Sibling of head size that also stretches the neck |
| Breast controls (3 to 8) on the male base | | Built for the female body; their effect on the male base has not been checked |

Values outside `[-0.5, 1.5]` are clamped before they reach the engine; NaN and infinity are dropped.

## Safety rules for adding pieces

- Never remove the body layers listed above (`heads`, `eyes`, `teeth`, `skintone`, `basetops`, `basebottoms`, `bodyuppers`, `bodylowers`, `fullbody`). Only strip covering clothes when the ped has both `basetops` and `basebottoms` (or `bodyuppers` and `bodylowers`); otherwise strip accessories only.
- A beard put on by itself floats in front of the face; it has to come with the head's outfit collection.
- Some NPC kit tops point at placeholder assets (asset pair `13B3A5B916AC7F30` / `8DC90D4805245ED9`) and draw nothing; do not list them.
- Anything that streams many pieces in a row must release each request: the game crashes at around 1,200 requests still held.

## How to recount

- **Repo counts**: parse the `WardrobeItem { ... }` rows of `WARDROBE_CATALOG` and `FULL_WARDROBE` and group by `slot`, `sub_category` and `gender`.
- **Pieces that draw**: the QA wardrobe sweep. With `AMERICASM_QA_CAPTURE_DIR` set and the Creator open, write `wardrobe_sweep.req` (`slots=all`) into that folder; the CSV it writes lists every piece with the time until it showed as worn.
- **Body controls**: the store's control list (`store + 0x20`, 12-byte entries `{id, type, _, slot}`, count at `store + 0x50`, values at `store + 0x68`) lists every control id of the ped; controls with type `0x2DEEFADD` are the body controls.
