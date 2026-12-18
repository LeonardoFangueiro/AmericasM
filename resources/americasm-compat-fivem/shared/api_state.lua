-- FiveM server/shared state getters that read entity or player state.
--
-- AmericasM's server only tracks what clients report (see GetVehicleState and the player
-- getters). A name here is one of three kinds, listed in Compat.StateGetterKinds:
--   "real"    answered from tracked state
--   "default" the server does not track this state: logs once and answers FiveM's value for
--             "nothing set" (see README, "State getters")
-- Real FiveM natives of the same name on the client always win: installIfMissing never
-- replaces an existing global.

local function toInt(v)
    return math.tointeger(tonumber(v))
end

local function liveVehicle(nid)
    if nid == nil or type(GetVehicleState) ~= "function" then
        return nil
    end
    local st = GetVehicleState(nid)
    return type(st) == "table" and st or nil
end

local VEHICLE_TYPES = {
    VEHICLE_TYPE_CAR = "automobile",
    VEHICLE_TYPE_BIKE = "bike",
    VEHICLE_TYPE_BICYCLE = "bicycle",
    VEHICLE_TYPE_BOAT = "boat",
    VEHICLE_TYPE_HELI = "heli",
    VEHICLE_TYPE_PLANE = "plane",
    VEHICLE_TYPE_SUBMARINE = "submarine",
    VEHICLE_TYPE_TRAILER = "trailer",
    VEHICLE_TYPE_TRAIN = "train",
    VEHICLE_TYPE_QUADBIKE = "bike",
    VEHICLE_TYPE_AUTOGYRO = "heli",
    VEHICLE_TYPE_BLIMP = "heli",
}
Compat.VEHICLE_TYPES = VEHICLE_TYPES

local real = {}

--- Lights: lightsOn, highbeamsOn from the driver's reported flag (0 normal, 1 low, 2 high).
function real.GetVehicleLightsState(vehicle)
    local st = liveVehicle(toInt(vehicle))
    local l = st and st.lights or 0
    return l == 1 or l == 2, l == 2
end

--- The engine is on or off here; there is no "starting" phase to report.
function real.IsVehicleEngineStarting(_vehicle)
    return false
end

--- FiveM's type string from a model declared in a converted resource's vehicles.meta.
function real.GetVehicleType(vehicle)
    local st = liveVehicle(toInt(vehicle))
    local model = st and st.model
    if model ~= nil and type(Compat.FindDataVehicle) == "function" then
        local d = Compat.FindDataVehicle(tostring(model))
        if d and VEHICLE_TYPES[d.type] then
            return VEHICLE_TYPES[d.type]
        end
    end
    Compat.Unsupported("GetVehicleType", "only models declared by a converted resource's vehicles.meta have a type")
    return nil
end

function real.GetPlayerMaxHealth(player)
    local pid = toInt(player)
    if pid and type(GetPedMaxHealth) == "function" then
        local ok, res = pcall(GetPedMaxHealth, pid)
        local v = ok and tonumber(res) or nil
        if v then
            return math.floor(v)
        end
    end
    return 200
end

function real.GetPlayerMaxArmour(_player)
    return 100
end

--- Nothing marks entities as no longer needed here: the server deletes them or the owner
--- mode decides, so this is false for every entity.
function real.HasEntityBeenMarkedAsNoLongerNeeded(_entity)
    return false
end

-- Name -> value FiveM answers when nothing is set; the server has no source for these.
local defaults = {
    CanHeliTailBoomBreak = true, DeleteTrain = false, DoesBoatSinkWhenWrecked = false,
    DoesTrainStopAtStations = true, GetAirDragMultiplierForPlayersVehicle = 1.0,
    GetHeliBodyHealth = 1000.0, GetHeliDisableExplodeFromBodyDamage = false,
    GetHeliEngineHealth = 1000.0, GetHeliGasTankHealth = 1000.0, GetHeliMainRotorDamageScale = 1.0,
    GetHeliMainRotorHealth = 1000.0, GetHeliPitchControl = 0.0, GetHeliRearRotorDamageScale = 1.0,
    GetHeliRearRotorHealth = 1000.0, GetHeliRollControl = 0.0, GetHeliTailRotorDamageScale = 1.0,
    GetHeliTailRotorHealth = 1000.0, GetHeliThrottleControl = 0.0, GetHeliYawControl = 0.0,
    GetIsHeliEngineRunning = false, GetIsVehiclePrimaryColourCustom = false,
    GetIsVehicleSecondaryColourCustom = false, GetPedDesiredHeading = 0.0, GetPedScriptTaskStage = 3,
    GetPedSourceOfDamage = 0, GetPedSpecificTaskType = 0, GetPedStealthMovement = false,
    GetPlayerFakeWantedLevel = 0, GetPlayerInvincible = false, GetPlayerMeleeWeaponDamageModifier = 1.0,
    GetPlayerTeam = 0, GetPlayerTimeInPursuit = -1, GetPlayerWeaponDamageModifier = 1.0,
    GetPlayerWeaponDefenseModifier = 1.0, GetPlayerWeaponDefenseModifier_2 = 1.0,
    GetThrusterSideRcsThrottle = 0.0, GetThrusterThrottle = 0.0, GetTrainBackwardCarriage = 0,
    GetTrainCarriageEngine = 0, GetTrainCarriageIndex = -1, GetTrainCruiseSpeed = 0.0,
    GetTrainDirection = true, GetTrainForwardCarriage = 0, GetTrainState = 0, GetTrainTrackIndex = 0,
    GetVehicleDashboardColour = 0, GetVehicleDoorStatus = 0, GetVehicleHandbrake = false,
    GetVehicleHomingLockonState = 0, GetVehicleHornType = 0, GetVehicleLockOnTarget = 0,
    GetVehicleNeonEnabled = false, GetVehicleRadioStationIndex = 255, GetVehicleRoofLivery = -1,
    GetVehicleSteeringAngle = 0.0, GetVehicleTotalRepairs = 0, HasVehicleBeenDamagedByBullets = false,
    HasVehicleBeenOwnedByPlayer = false, IsBoatAnchoredAndFrozen = false, IsBoatWrecked = false,
    IsFlashLightOn = false, IsHeliTailBoomBroken = false, IsPedHandcuffed = false,
    IsPlayerEvadingWantedLevel = false, IsPlayerInFreeCamMode = false, IsPlayerUsingSuperJump = false,
    IsTrainCaboose = false, NetworkGetVoiceProximityOverrideForPlayer = 0,
}
-- Names whose FiveM answer is several values or a vector.
local multi = {
    GetPlayerCameraRotation = { 0.0, 0.0, 0.0 }, GetPlayerFocusPos = { 0.0, 0.0, 0.0 },
    GetPlayerWantedCentrePosition = { 0.0, 0.0, 0.0 }, GetVehicleCustomPrimaryColour = { 0, 0, 0 },
    GetVehicleCustomSecondaryColour = { 0, 0, 0 }, GetVehicleFlightNozzlePosition = { 0.0 },
    GetVehicleHeadlightsColour = { 0 }, GetVehicleInteriorColour = { 0 },
    GetVehicleNeonColour = { 255, 0, 255 }, GetVehicleTyreSmokeColor = { 255, 255, 255 },
}

-- On a client only the names FiveM declares for both sides are installed.
local SHARED_SIDE = {
    DoesTrainStopAtStations = true, GetPlayerMeleeWeaponDamageModifier = true,
    GetPlayerWeaponDamageModifier = true, GetPlayerWeaponDefenseModifier = true,
    GetPlayerWeaponDefenseModifier_2 = true, GetTrainCruiseSpeed = true, GetTrainDirection = true,
    GetTrainState = true, GetTrainTrackIndex = true, GetVehicleHandbrake = true,
    GetVehicleSteeringAngle = true, GetVehicleType = true, IsVehicleEngineStarting = true,
}

local api = {}
local kinds = {}
for name, fn in pairs(real) do
    api[name] = fn
    kinds[name] = "real"
end
for name, value in pairs(defaults) do
    api[name] = Compat.UnsupportedStub(name, value, "the server does not track this state")
    kinds[name] = "default"
end
for name, values in pairs(multi) do
    api[name] = function()
        Compat.Unsupported(name, "the server does not track this state")
        return table.unpack(values)
    end
    kinds[name] = "default"
end
Compat.StateGetters = api
Compat.StateGetterKinds = kinds

Compat._registerSideInstaller(function(installIfMissing)
    local added = {}
    local names = {}
    for name in pairs(api) do
        if Compat.IS_SERVER or SHARED_SIDE[name] then
            names[#names + 1] = name
        end
    end
    table.sort(names)
    for _, name in ipairs(names) do
        if installIfMissing(name, api[name]) then
            added[#added + 1] = name
        end
    end
    return added
end)

if (type(exports) == "function" or type(exports) == "table") then
    exports("CallStateGetter", function(name, ...)
        local fn = api[name]
        if fn == nil then
            return nil
        end
        return fn(...)
    end)
    exports("StateGetterKinds", function()
        return kinds
    end)
end
