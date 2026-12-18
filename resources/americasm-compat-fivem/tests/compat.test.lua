-- Headless checks for the FiveM compatibility layer (`americasm-cli test resources/americasm-compat-fivem`).

local function expectSelfTest(side, result)
    Test.assert(type(result) == "table", side .. " SelfTest returned a table")
    if not result.ok then
        local failures = result.failures or {}
        error(side .. " SelfTest failed: " .. table.concat(failures, "; "))
    end
    Test.assert((result.checks or 0) >= 20, side .. " SelfTest ran its checks")
end

expectSelfTest("server", Test.callServerExport("americasm-compat-fivem", "SelfTest"))
expectSelfTest("client", Test.callClientExport("americasm-compat-fivem", "SelfTest"))

Test.connectPlayer(3, "Alice")
Test.connectPlayer(7, "Bob")
Test.advanceTicks(2)

local players = Test.callServerExport("americasm-compat-fivem", "GetPlayers")
Test.assert(type(players) == "table", "GetPlayers returns a list")
local seen = {}
for _, id in ipairs(players) do
    seen[id] = true
end
Test.assert(seen[3] and seen[7], "GetPlayers lists connected players")
Test.assertEq(Test.callServerExport("americasm-compat-fivem", "DoesPlayerExist", 3), true, "DoesPlayerExist: connected")
Test.assertEq(Test.callServerExport("americasm-compat-fivem", "DoesPlayerExist", 99), false, "DoesPlayerExist: unknown")
local online = Test.callServerExport("americasm-compat-fivem", "GetPlayerTimeOnline", 3)
Test.assert(type(online) == "number" and online >= 0, "GetPlayerTimeOnline is seconds")
local pedPool = Test.callServerExport("americasm-compat-fivem", "GetGamePool", "CPed")
Test.assert(type(pedPool) == "table" and #pedPool >= 2, "GetGamePool CPed lists player peds")
Test.assertEq(#Test.callServerExport("americasm-compat-fivem", "GetGamePool", "CPickup"), 0, "GetGamePool unknown pool is empty")

-- Looks: with no character creator running, players may change their look from client
-- scripts; a request with junk fields is cleaned and does not error.
Test.assert(Test.callServerExport("americasm-compat-fivem", "ClientAppearanceAllowed", 3) == true,
    "client looks are allowed when the character creator is not running")
Test.triggerServerEvent(3, "americasm-compat:appearance", { top = 2, evil = "x", model = "mp_m_freemode_01" })
Test.advanceTicks(1)

-- DrawMarker: the same marker drawn again stays one marker; markers go away once scripts
-- stop drawing them.
local function draw(markerType, x)
    Test.callClientExport("americasm-compat-fivem", "DrawMarker", markerType, x, 20.0, 30.0,
        0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 1.5, 1.5, 1.0, 255, 0, 0, 200)
end
local function markerCount()
    return Test.callClientExport("americasm-compat-fivem", "DrawnMarkerCount")
end
draw(1, 10.0)
draw(1, 10.0)
Test.assertEq(markerCount(), 1, "a marker drawn twice is one marker")
draw(2, 40.0)
Test.assertEq(markerCount(), 2, "a second marker is added")
Test.advanceTicks(40, 50)
Test.assertEq(markerCount(), 0, "markers are removed once scripts stop drawing them")

-- Vehicles from converted resources' vehicles.meta are listed and found by model name.
Test.assertEq(Test.callServerExport("americasm-compat-fivem", "RegisterDataVehicles", "my-cars", {
    { model = "MyCar", name = "MYCAR", type = "VEHICLE_TYPE_CAR", class = "VC_SUPER" },
    { model = "mybike", name = "MYBIKE", type = "VEHICLE_TYPE_BIKE" },
}), 2, "vehicles registered")
local found = Test.callServerExport("americasm-compat-fivem", "FindDataVehicle", "MYCAR")
Test.assert(type(found) == "table" and found.model == "mycar" and found.resource == "my-cars", "vehicle found by model name")
Test.assertEq(#Test.callServerExport("americasm-compat-fivem", "GetDataVehicles"), 2, "vehicles listed")

-- Plates live in the vehicle's veh:plate state bag: the server cleans and stores them, and
-- client scripts read them back through the vehicle handle. (The harness does not copy server
-- bags into the client's script cache, so only the client's empty case is checked here.)
Test.assert(Test.callServerExport("americasm-compat-fivem", "SetVehicleNumberPlateText", 42, "ab-12 c!d") == true,
    "server sets a plate")
Test.assertEq(Test.callServerExport("americasm-compat-fivem", "GetVehicleNumberPlateText", 42), "AB-12 CD",
    "server reads the cleaned plate")
Test.assertEq(Test.callServerExport("americasm-compat-fivem", "GetVehicleNumberPlateText", 43), "",
    "a vehicle without a plate reads empty")
Test.assertEq(Test.callClientExport("americasm-compat-fivem", "GetVehicleNumberPlateText", 5), "",
    "a handle that is not a vehicle has no plate")

-- Shared fuel: a tank change under 0.5% is not reported or applied; 0.5% or more is.
Test.assertEq(Test.callClientExport("americasm-compat-fivem", "FuelShareDue", 50.0, 50.4), false, "fuel change under 0.5% is ignored")
Test.assertEq(Test.callClientExport("americasm-compat-fivem", "FuelShareDue", 50.0, 49.5), true, "fuel change of 0.5% is shared")

-- Motion from position samples: 0.5 m per 100 ms reads 5 m/s; a teleport or a sample older
-- than a second restarts the measurement instead of reporting a wrong speed.
local function step(m, x, t)
    return Test.callClientExport("americasm-compat-fivem", "MotionStep", m, x, 0.0, 0.0, t)
end
local m = step(nil, 0.0, 1000)
Test.assertEq(m.vx, 0.0, "the first sample has no speed")
for i = 1, 10 do
    m = step(m, i * 0.5, 1000 + i * 100)
end
Test.assert(math.abs(m.vx - 5.0) < 1e-6 and m.vy == 0.0, "walking 0.5 m per 100 ms reads 5 m/s")
Test.assertEq(step(m, m.x, m.t).vx, m.vx, "a second sample at the same time keeps the speed")
Test.assertEq(step(m, m.x + 500.0, m.t + 100).vx, 0.0, "a teleport is not reported as speed")
Test.assertEq(step(m, m.x + 5.0, m.t + 2000).vx, 0.0, "a sample older than 1 s restarts the measurement")

-- Offsets: (0, 0, 0) is the ped itself, z is up.
Test.setLocalPlayerPos(10.0, 20.0, 30.0)
local up = Test.callClientExport("americasm-compat-fivem", "GetOffsetFromEntityInWorldCoords", -1, 0.0, 0.0, 2.0)
Test.assert(math.abs(up.x - 10.0) < 1e-3 and math.abs(up.y - 20.0) < 1e-3 and math.abs(up.z - 32.0) < 1e-3, "offset z is straight up")
local fwd = Test.callClientExport("americasm-compat-fivem", "GetEntityForwardVector", -1)
Test.assert(math.abs(math.sqrt(fwd.x * fwd.x + fwd.y * fwd.y) - 1.0) < 1e-3 and fwd.z == 0.0, "the forward vector is a flat unit vector")
local ahead = Test.callClientExport("americasm-compat-fivem", "GetOffsetFromEntityInWorldCoords", -1, 0.0, 3.0, 0.0)
Test.assert(math.abs(ahead.x - (10.0 + fwd.x * 3.0)) < 1e-3 and math.abs(ahead.y - (20.0 + fwd.y * 3.0)) < 1e-3, "offset y is along the forward vector")

-- Weapons: the game's own hash matches exactly; legacy WEAPON_* names match an owned weapon of
-- the same kind; unknown or missing kinds match nothing.
local owned = {
    { hash = 0xDEAD0001, group = "pistol", label = "", held = false },
    { hash = 0xDEAD0002, group = "rifle", label = "", held = true },
    { hash = 0xDEAD0003, group = "gadget", label = "Fishing rod", held = false },
}
local function find(hash)
    local w = Test.callClientExport("americasm-compat-fivem", "FindOwnedWeapon", owned, hash)
    return w and w.hash or nil
end
Test.assertEq(find(0xDEAD0002), 0xDEAD0002, "the game's own hash finds its weapon")
Test.assertEq(find("WEAPON_PISTOL"), 0xDEAD0001, "WEAPON_PISTOL finds the owned pistol")
Test.assertEq(find("weapon_carbinerifle"), 0xDEAD0002, "legacy names are case-insensitive and match by kind")
Test.assertEq(find(GetHashKey and GetHashKey("WEAPON_ASSAULTRIFLE") or "WEAPON_ASSAULTRIFLE"), 0xDEAD0002, "a legacy hash (signed) matches like its name")
Test.assertEq(find("WEAPON_PUMPSHOTGUN"), nil, "a kind the player does not own matches nothing")
Test.assertEq(find("WEAPON_DOES_NOT_EXIST"), nil, "an unknown name matches nothing")
Test.assertEq(find(0), nil, "hash 0 matches nothing")
Test.assertEq(Test.callClientExport("americasm-compat-fivem", "WeaponGroupArmedFlags", "melee"), 1, "melee is IsPedArmed flag 1")
Test.assertEq(Test.callClientExport("americasm-compat-fivem", "WeaponGroupArmedFlags", "thrown"), 2, "thrown is flag 2")
Test.assertEq(Test.callClientExport("americasm-compat-fivem", "WeaponGroupArmedFlags", "rifle"), 4, "guns are flag 4")
Test.assertEq(Test.callClientExport("americasm-compat-fivem", "WeaponGroupArmedFlags", "gadget"), 0, "gadgets do not arm the ped")

-- Entity finders (P-cli batch 1): walk the known peds, close the walk; none known -> (-1, 0).
do
    local function call(name, ...) return Test.callClientExport("americasm-compat-fivem", name, ...) end
    Test.assertEq(call("GetCurrentGameName"), "gta5", "GetCurrentGameName")
    local peds = call("FindWalk", "Ped")
    Test.assert(peds.handle ~= -1 and #peds.entities >= 2, "Find*Ped walks every known ped")
    Test.assertEq(peds.open, 0, "EndFindPed closes the walk")
    local objs = call("FindWalk", "Object")
    Test.assertEq(objs.handle, -1, "FindFirstObject with no known objects")
    Test.assertEq(#objs.entities, 0, "no objects listed")
end

-- Voice channels and the talking override.
do
    local function call(name, ...) return Test.callClientExport("americasm-compat-fivem", "CallCompat", name, ...) end
    local me = call("LocalServerId")
    local known = call("GetPlayerFromServerId", me) ~= -1
    Test.assertEq(call("MumbleDoesChannelExist", me), known, "a known player's id is a channel")
    Test.assertEq(call("MumbleDoesChannelExist", 999), false, "an unknown id is no channel")
    Test.assertEq(call("MumbleDoesChannelExist", -1), false, "-1 is no channel")
    call("MumbleSetVoiceChannel", 555)
    Test.assertEq(call("MumbleDoesChannelExist", 555), true, "our own channel exists")
    call("MumbleClearVoiceChannel")
    Test.assertEq(call("MumbleDoesChannelExist", 555), false, "cleared channel is gone")
    Test.assertEq(call("MumbleIsPlayerTalking", 7), false, "player 7 is quiet")
    call("SetPlayerTalkingOverride", 7, true)
    Test.assertEq(call("MumbleIsPlayerTalking", 7), true, "the override makes player 7 talk")
    call("SetPlayerTalkingOverride", 7, false)
    Test.assertEq(call("MumbleIsPlayerTalking", 7), false, "override off")
end

-- NUI callback types and raw NUI callbacks.
do
    local function call(name, ...) return Test.callClientExport("americasm-compat-fivem", "CallCompat", name, ...) end
    local t = call("NuiCallbackProbe", "type", "openMenu", { a = 1 })
    Test.assertEq(t.registered, true, "RegisterNuiCallbackType registers a NUI callback")
    local r = call("NuiCallbackProbe", "raw", "rawThing", { x = 5 })
    Test.assertEq(r.registered, true, "RegisterRawNuiCallback registers a NUI callback")
    Test.assertEq(r.requests, 1, "the raw handler got one request")
    Test.assertEq(r.answer.method, "POST", "raw request method")
    Test.assertEq(r.answer.path, "/rawThing", "raw request path")
    Test.assertEq(r.answer.echo, '{"x":5}', "raw request body is the posted JSON text")
    Test.assertEq(r.after.status, 404, "after UnregisterRawNuiCallback the page gets 404")
end

-- Packed server events (`TriggerServerEventInternal`). Payloads go as hex: binary strings do
-- not cross exports.
do
    local function call(name, ...) return Test.callClientExport("americasm-compat-fivem", "CallCompat", name, ...) end
    local function unpackHex(hex)
        return Test.callClientExport("americasm-compat-fivem", "CallCompat", "UnpackHexPayload", hex)
    end
    -- MessagePack [1, "hi", true, nil, -3, 2.5, {a=7}]
    local args = unpackHex("9701a26869c3c0fdcb400400000000000081a16107")
    Test.assertEq(args.n, 7, "seven arguments")
    Test.assertEq(args.a1, 1, "positive fixint")
    Test.assertEq(args.a2, "hi", "fixstr")
    Test.assertEq(args.a3, true, "true")
    Test.assertEq(args.a5, -3, "negative fixint")
    Test.assertEq(args.a6, 2.5, "float64")
    Test.assertEq(args.a7.a, 7, "fixmap")
    Test.assertEq(unpackHex("9201"), nil, "a truncated payload is refused")
    Test.assertEq(unpackHex("c1"), nil, "an unknown type is refused")
    -- {[2^40] = 1}: a map key far past the payload is not an argument list.
    Test.assertEq(unpackHex("81cf000001000000000001"), nil, "a huge index is refused")
    Test.assertEq(unpackHex("91d7010000000000000000"), nil, "ext types (packed vectors) are refused")
    Test.assertEq(call("SendHexPayload", "x:y", "c1"), false, "bad payload sends nothing")
    Test.assertEq(call("SendHexPayload", "x:y", "9105"), true, "a packed event is sent")
end

-- FiveM getters on the game's natives (stamina, fuel, speed), with fake natives.
do
    local r = Test.callClientExport("americasm-compat-fivem", "CallCompat", "NativeGettersProbe")
    Test.assertEq(r.stamina, 40.0, "GetPlayerStamina reads the ped's stamina")
    Test.assertEq(r.max, 100.0, "GetPlayerMaxStamina reads the ped's maximum")
    Test.assertEq(r.set, true, "SetPlayerStamina sets it")
    Test.assertEq(r.firstDelta, 30.0, "by adding the difference")
    Test.assertEq(r.after, 70.0, "stamina is now 70")
    Test.assertEq(r.over, 100.0, "a value above the maximum stops at the maximum")
    Test.assertEq(r.bad, false, "a non-number sets nothing")
    Test.assertEq(r.calls, 2, "two changes reached the game")
    Test.assertEq(r.usesFuel, true, "a car with a tank uses fuel")
    Test.assertEq(r.bikeFuel, false, "a vehicle without a tank does not")
    Test.assertEq(r.gauge, 0.25, "the fuel gauge is the tank's fraction")
    Test.assertEq(r.noTank, 0.0, "no tank reads empty")
    Test.assertEq(r.speed, 12.5, "the speedometer reads the speed")
    Test.assertEq(r.train, 12.5, "GetTrainSpeed reads the train's speed")
    Test.assertEq(r.enhanced, false, "this is not GTA V Enhanced")
end

-- Picking an entity under a screen point or the cursor, with a fake camera and probe.
do
    local r = Test.callClientExport("americasm-compat-fivem", "CallCompat", "EntitySelectProbe")
    Test.assertEq(r.centre, 88, "the car under the screen centre is picked")
    Test.assertEq(r.corner, 0, "nothing under the corner")
    Test.assertEq(r.outside, 0, "a point off the screen picks nothing")
    Test.assertEq(r.cursor, 88, "the cursor at the centre picks the car")
    Test.assertEq(r.toY, 1000.0, "the probe reaches 1000 m")
    Test.assertEq(r.flags, 2, "the script's hit flags go to the probe")
    Test.assertEq(r.defaultFlags, -1, "no flags hit everything")
    Test.assertEq(r.ignore, 5, "the player's own character is ignored")
    Test.assertEq(r.probes, 3, "a point off the screen casts nothing")
end
