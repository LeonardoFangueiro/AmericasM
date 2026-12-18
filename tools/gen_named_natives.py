#!/usr/bin/env python3
"""Builds resources/americasm-compat-fivem/client/natives_named.lua from a NativeDB natives.json.

Usage: python3 tools/gen_named_natives.py <natives.json> [out.lua]

Each named native becomes four values (name, hash, return code, parameter codes), which the Lua side turns into a
FiveM-style global (`GetEntityCoords(...)` and so on) when a script has not defined it already.

Kept: natives with a real name whose argument cells match their parameters, plus the few
unnamed ones in KNOWN_NAMES that the client already uses. Dropped: other unnamed natives, names the database marks as contradicting the binary, parameters of unknown size
(`Any*`), and calls over the script runtime's argument and out-pointer limits.

Codes. Return: 0 void, i int, f float, b bool, e entity handle, v vector, s string.
Parameters: i int, f float, b bool, h hash, e entity handle, v vector, s string, a any,
I int out, F float out, B bool out, V vector out, E entity handle in and out (a pointer to the
handle, which the native may clear).
"""

import json
import sys

DROP_CONFIDENCE = {"unnamed", "guide-order-conflict", "verified-deny"}
# Natives the database leaves unnamed whose behaviour the client already relies on
# (see crates/americasm-client-asi/src/native_hashes.rs).
KNOWN_NAMES = {
    "0x6E20D1C36CF323AE": "SMASH_VEHICLE_WINDOW",
    "0x224E1DBA852E7778": "SET_GAMEPLAY_CAM_WORLD_HEADING",
    # Vehicle look bag: fitted part, colour, wheel, neon and livery recipe items.
    "0xF8D9720AB9633C40": "ADD_VEHICLE_CUSTOM_ITEM",
    "0xBAF45734DD937C4E": "REMOVE_VEHICLE_CUSTOM_ITEM",
    # Fuel: VISE (MIT) docs/re-deep/vehicle-physics-controls-1.0.2.1.md, static RE of this build,
    # and Kerosene (MIT) research/vehicles/NOTES.md, refuel and infinite fuel checked in game.
    "0x27AF2B2CB362AC7B": "_SET_PETROL_LEVEL_FRACTION",
    "0x6B5AE56CDDA2D72A": "_SET_MIN_PETROL_LEVEL_FRACTION",
    "0x9D3825FF88C2ACF0": "_GET_VEHICLE_PETROL_CAPACITY_AND_LEVEL",
}
# Natives the database names but types only as Any*: each takes a pointer to a 16-byte entity
# handle. Checked in this build's handlers: SET_ENTITY_AS_NO_LONGER_NEEDED reads the handle at
# [p] and [p+8] and clears both on success; the others hand the same pointer on.
ENTITY_POINTER_NATIVES = {
    "0x42E65B68B32C7387": "DELETE_ENTITY",
    "0x066C9A3A33F10EBF": "DELETE_PED",
    "0x73B58F071DF56F62": "DELETE_VEHICLE",
    "0x78DD3D9C6CE6EBD9": "DELETE_OBJECT",
    "0xE9D4698BB68E2D07": "SET_ENTITY_AS_NO_LONGER_NEEDED",
    "0xC9AB631CDA6A22BD": "SET_PED_AS_NO_LONGER_NEEDED",
    "0xBE729DC69D64058B": "SET_VEHICLE_AS_NO_LONGER_NEEDED",
    "0xA45A5C19C51DD214": "SET_OBJECT_AS_NO_LONGER_NEEDED",
}
KNOWN_NAMES.update(ENTITY_POINTER_NATIVES)
# Parameter types for KNOWN_NAMES natives the database only types as Any.
KNOWN_PARAMS = {
    "0x9D3825FF88C2ACF0": ["Vehicle", "float*", "float*"],
}
KNOWN_PARAMS.update({h: ["Entity*"] for h in ENTITY_POINTER_NATIVES})
MAX_ARGS = 24
MAX_POINTERS = 8

PARAM = {
    "int": "i",
    "float": "f",
    "BOOL": "b",
    "Hash": "h",
    "const char*": "s",
    "Vector3": "v",
    "Any": "a",
    "int*": "I",
    "Hash*": "I",
    "float*": "F",
    "BOOL*": "B",
    "Vector3*": "V",
    "Entity*": "E",
}
RET = {"void": "0", "int": "i", "Hash": "i", "Any": "i", "float": "f", "BOOL": "b",
       "Vector3": "v", "const char*": "s", "char*": "s"}


def lua_name(native):
    """GET_GROUND_Z_FOR_3D_COORD -> GetGroundZFor_3dCoord; a leading underscore is dropped."""
    out = []
    for part in native.lstrip("_").split("_"):
        if not part:
            continue
        word = part[0].upper() + part[1:].lower()
        out.append("_" + word.lower() if part[0].isdigit() else word)
    return "".join(out)


def param_code(ptype, cells):
    if ptype in PARAM:
        code = PARAM[ptype]
        if code == "a" and cells == 2:
            return "e"
        want = 2 if code == "v" else 1
        return code if cells == want else None
    if ptype.endswith("*") or "[" in ptype:
        return None
    # Ped, Entity, Vehicle, Object, Blip, Cam... are 16-byte handles in two cells.
    return "e" if cells == 2 else "i"


def ret_code(rtype, retc):
    if rtype in RET:
        code = RET[rtype]
        if code == "v":
            return code if retc == 2 else None
        if code == "i" and retc == 2:
            return "e"
        return code if retc <= 1 else None
    if "[" in rtype or rtype.endswith("*"):
        return None
    return "e" if retc == 2 else "i"


def build(db):
    rows = {}
    for namespace in sorted(db):
        for hash_text, nat in sorted(db[namespace].items()):
            name = nat.get("name", "")
            vi = nat.get("vi", {})
            if hash_text.upper().replace("0X", "0x") in KNOWN_NAMES:
                name = KNOWN_NAMES[hash_text.upper().replace("0X", "0x")]
                vi = dict(vi, confidence="known")
            if not name or name.startswith("_0x") or vi.get("confidence") in DROP_CONFIDENCE:
                continue
            params = nat.get("params", [])
            known_types = KNOWN_PARAMS.get(hash_text.upper().replace("0X", "0x"))
            if known_types is not None and len(known_types) == len(params):
                params = [dict(p, type=t) for p, t in zip(params, known_types)]
            cells = vi.get("cells", [])
            if len(cells) != len(params):
                continue
            codes = [param_code(p["type"], c) for p, c in zip(params, cells)]
            ret = ret_code(nat.get("return_type", "void"), vi.get("retc", 0))
            if ret is None or None in codes:
                continue
            if len(codes) > MAX_ARGS or sum(c in "IFBV" for c in codes) > MAX_POINTERS:
                continue
            lname = lua_name(name)
            prev = rows.get(lname)
            # An underscore-less database name wins over a community name for the same global.
            if prev is not None and not (prev[0].startswith("_") and not name.startswith("_")):
                continue
            rows[lname] = (name, int(hash_text, 16), ret, "".join(codes) or "-")
    return rows


def main():
    if len(sys.argv) < 2:
        sys.exit(__doc__)
    with open(sys.argv[1], encoding="utf-8") as f:
        db = json.load(f)
    out = sys.argv[2] if len(sys.argv) > 2 else (
        "resources/americasm-compat-fivem/client/natives_named.lua")
    rows = build(db)
    lines = [f'"{n}", 0x{h:016X}, "{r}", "{p}",' for n, (_, h, r, p) in sorted(rows.items())]
    with open(out, "w", encoding="utf-8", newline="\n") as f:
        f.write("-- Generated by tools/gen_named_natives.py. Do not edit by hand.\n")
        f.write("-- Native names and signatures: CC BY 4.0 data, credited in THIRD_PARTY_NOTICES.md.\n")
        f.write("-- Changed: FiveM-style names, types turned into one-letter codes.\n")
        f.write("local type = type\n")
        f.write("Compat = Compat or {}\n")
        f.write("-- Four values per native: name, hash, return code, parameter codes.\n")
        f.write("Compat._namedNatives = {\n")
        f.write("\n".join(lines))
        f.write("\n}\n")
    print(f"{len(lines)} natives -> {out}")


if __name__ == "__main__":
    main()
