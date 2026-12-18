-- Every FiveM state getter the compat layer adds (the P-srv list) answers, and the three kinds
-- of answer are what the table says.
local R = "americasm-compat-fivem"
local names = {
    "CanHeliTailBoomBreak",
    "DeleteTrain",
    "DoesBoatSinkWhenWrecked",
    "DoesTrainStopAtStations",
    "GetAirDragMultiplierForPlayersVehicle",
    "GetHeliBodyHealth",
    "GetHeliDisableExplodeFromBodyDamage",
    "GetHeliEngineHealth",
    "GetHeliGasTankHealth",
    "GetHeliMainRotorDamageScale",
    "GetHeliMainRotorHealth",
    "GetHeliPitchControl",
    "GetHeliRearRotorDamageScale",
    "GetHeliRearRotorHealth",
    "GetHeliRollControl",
    "GetHeliTailRotorDamageScale",
    "GetHeliTailRotorHealth",
    "GetHeliThrottleControl",
    "GetHeliYawControl",
    "GetIsHeliEngineRunning",
    "GetIsVehiclePrimaryColourCustom",
    "GetIsVehicleSecondaryColourCustom",
    "GetPedDesiredHeading",
    "GetPedScriptTaskStage",
    "GetPedSourceOfDamage",
    "GetPedSpecificTaskType",
    "GetPedStealthMovement",
    "GetPlayerCameraRotation",
    "GetPlayerFakeWantedLevel",
    "GetPlayerFocusPos",
    "GetPlayerInvincible",
    "GetPlayerMaxArmour",
    "GetPlayerMaxHealth",
    "GetPlayerMeleeWeaponDamageModifier",
    "GetPlayerTeam",
    "GetPlayerTimeInPursuit",
    "GetPlayerWantedCentrePosition",
    "GetPlayerWeaponDamageModifier",
    "GetPlayerWeaponDefenseModifier",
    "GetPlayerWeaponDefenseModifier_2",
    "GetThrusterSideRcsThrottle",
    "GetThrusterThrottle",
    "GetTrainBackwardCarriage",
    "GetTrainCarriageEngine",
    "GetTrainCarriageIndex",
    "GetTrainCruiseSpeed",
    "GetTrainDirection",
    "GetTrainForwardCarriage",
    "GetTrainState",
    "GetTrainTrackIndex",
    "GetVehicleCustomPrimaryColour",
    "GetVehicleCustomSecondaryColour",
    "GetVehicleDashboardColour",
    "GetVehicleDoorStatus",
    "GetVehicleFlightNozzlePosition",
    "GetVehicleHandbrake",
    "GetVehicleHeadlightsColour",
    "GetVehicleHomingLockonState",
    "GetVehicleHornType",
    "GetVehicleInteriorColour",
    "GetVehicleLightsState",
    "GetVehicleLockOnTarget",
    "GetVehicleNeonColour",
    "GetVehicleNeonEnabled",
    "GetVehicleRadioStationIndex",
    "GetVehicleRoofLivery",
    "GetVehicleSteeringAngle",
    "GetVehicleTotalRepairs",
    "GetVehicleType",
    "GetVehicleTyreSmokeColor",
    "HasEntityBeenMarkedAsNoLongerNeeded",
    "HasVehicleBeenDamagedByBullets",
    "HasVehicleBeenOwnedByPlayer",
    "IsBoatAnchoredAndFrozen",
    "IsBoatWrecked",
    "IsFlashLightOn",
    "IsHeliTailBoomBroken",
    "IsPedHandcuffed",
    "IsPlayerEvadingWantedLevel",
    "IsPlayerInFreeCamMode",
    "IsPlayerUsingSuperJump",
    "IsTrainCaboose",
    "IsVehicleEngineStarting",
    "NetworkGetVoiceProximityOverrideForPlayer",
}
local kinds = Test.callServerExport(R, "StateGetterKinds")
Test.assertEq(type(kinds), "table", "state getter kinds listed")
for _, name in ipairs(names) do
    Test.assert(kinds[name] == "real" or kinds[name] == "default", name .. " is registered")
    -- Must not error; a vector or colour getter returns its first value here.
    Test.callServerExport(R, "CallStateGetter", name, 1)
end
Test.assertEq(Test.callServerExport(R, "CallStateGetter", "NoSuchGetter"), nil, "unknown name is nil")
Test.assertEq(Test.callServerExport(R, "CallStateGetter", "GetPlayerMaxArmour", 1), 100, "max armour")
Test.assertEq(Test.callServerExport(R, "CallStateGetter", "GetPlayerMaxHealth", 1), 200, "max health")
Test.assertEq(Test.callServerExport(R, "CallStateGetter", "HasEntityBeenMarkedAsNoLongerNeeded", 9), false, "never marked")
Test.assertEq(Test.callServerExport(R, "CallStateGetter", "IsVehicleEngineStarting", 9), false, "no starting phase")
Test.assertEq(Test.callServerExport(R, "CallStateGetter", "GetVehicleLightsState", 9), false, "unknown car: lights off")
Test.assertEq(Test.callServerExport(R, "CallStateGetter", "GetHeliBodyHealth", 9), 1000.0, "untracked: FiveM's nothing-set value")
Test.assertEq(kinds.GetVehicleLightsState, "real", "lights are tracked")
Test.assertEq(kinds.GetHeliBodyHealth, "default", "heli health is not tracked")
