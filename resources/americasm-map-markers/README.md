# `americasm-map-markers`

Configurable and persistent custom map markers for AmericasM servers.

## Features

- **No scripting required for owners:** Add markers directly in `shared/config.lua`.
- **Runtime persistence:** Markers created with `/marker add` or the server `addMarker` export are saved to `americasm_map_markers` via `americasm-mysql` and restored on restart.
- **Map & minimap blips:** Uses native AmericasM blip functions (`AddBlipForCoord`, `AddBlipForRadius`, `SetBlipSprite`, `SetBlipColour`, `SetBlipScale`, `SetBlipAsShortRange`, and blip name text commands).
- **Proximity 3D ground markers:** Optional 3D markers draw only while the player is within `draw_distance` using `lib.points` from `americasm-lib` (zero idle `Wait(0)` loops).
- **Optional ASX job filter:** Set `job = "police"` (or any ASX job name) to restrict visibility when `asx-core` is running; ignored when ASX is not active.
- **Clean restart:** `onResourceStop` removes every blip, radius blip, proximity point, and world marker handle with zero leaks.

## Configuration (`shared/config.lua`)

```lua
MapMarkersConfig = {
    markers = {
        {
            id = "harbor_garage",
            label = "Harbor Garage",
            coords = { x = -5284.2, y = 3466.2, z = 65.9 },
            sprite = 50,
            colour = 3,
            scale = 0.9,
            short_range = true,
            marker = {
                type = 1,
                size = { x = 1.5, y = 1.5, z = 1.0 },
                colour = { r = 93, g = 182, b = 229, a = 180 },
                draw_distance = 25.0,
            },
        },
    },
}
```

### Fields

| Field | Type | Default | Constraints |
|---|---|---|---|
| `id` | string | required in config | 1..64 chars (`A-Z`, `a-z`, `0-9`, `_`, `-`, `.`, `:`), unique |
| `label` | string | required | 1..64 chars (control characters stripped) |
| `coords` | `{ x, y, z }` | required | finite numbers within `+/-20000` |
| `sprite` | integer | `1` | `0..1000` |
| `colour` | integer | `0` | `0..85` |
| `scale` | number | `0.9` | `0.05..10.0` |
| `short_range` | boolean | `true` | boolean |
| `radius` | number | `nil` | `(0, 10000.0]` metres (adds a translucent radius blip) |
| `job` | string | `nil` | 1..64 chars (`A-Z`, `a-z`, `0-9`, `_`, `-`), matched when `asx-core` is running |
| `marker` | table | `nil` | `{ type = 0..43, size = number\|{x,y,z}, colour = {r,g,b,a}, draw_distance = 1..500 }` |

## Admin Commands

Gated on ACE permission `command.marker` (same helper as `americasm-admin`):

- `/marker add <label> [sprite] [colour]`: creates a persistent marker at the admin's current position.
- `/marker remove <id>`: removes a marker by ID (and deletes it from the database if runtime-created).
- `/marker list`: lists all active config and runtime markers.

## Server Exports

```lua
local id, err = exports["americasm-map-markers"]:addMarker({
    label = "Supply Drop",
    coords = { x = -5310.0, y = 3480.0, z = 66.5 },
    sprite = 52,
    colour = 2,
})

local ok, err = exports["americasm-map-markers"]:updateMarker(id, {
    label = "Updated Supply Drop",
    colour = 5,
})

local all = exports["americasm-map-markers"]:getMarkers()
local removed = exports["americasm-map-markers"]:removeMarker(id)
```
