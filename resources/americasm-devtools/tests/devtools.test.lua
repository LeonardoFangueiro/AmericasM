-- americasm-devtools: the ACE check and the coordinate formats.

Test.connectPlayer(1, "Dev")
Test.advanceTicks(2)

Test.assertEq(Test.callServerExport("americasm-devtools", "IsAllowed", 1), false, "no ACE, no devtools")
Test.assertEq(Test.callServerExport("americasm-devtools", "IsAllowed", 0), true, "the console may")
Test.grantAce("identifier.cta:0000000000000001", "devtools", true)
Test.assertEq(Test.callServerExport("americasm-devtools", "IsAllowed", 1), true, "ACE devtools allows")

local f = Test.callClientExport("americasm-devtools", "FormatCoords", 100.123, -20.5, 30.0, 270.456)
Test.assertEq(f.vector3, "vector3(100.12, -20.50, 30.00)", "vector3 text")
Test.assertEq(f.vector4, "vector4(100.12, -20.50, 30.00, 270.46)", "vector4 text")
Test.assertEq(f.json, '{"x":100.12,"y":-20.50,"z":30.00,"heading":270.46}', "json text")
Test.assertEq(Test.callClientExport("americasm-devtools", "IsHudOn"), false, "HUD starts off")

-- World clock and weather go through the ACE check.
local ok = Test.callServerExport("americasm-devtools", "SetTime", 2, 22, 30)
Test.assertEq(ok, false, "no devtools, no clock change")
ok = Test.callServerExport("americasm-devtools", "SetTime", 1, 22, 30)
Test.assertEq(ok, true, "devtools sets the clock")
ok = Test.callServerExport("americasm-devtools", "SetTime", 1, 25, 0)
Test.assertEq(ok, false, "hour out of range")
ok = Test.callServerExport("americasm-devtools", "SetWeather", 1, "rain")
Test.assertEq(ok, true, "devtools sets the weather")
Test.assertEq(Test.callServerExport("americasm-devtools", "SetWeather", 1, "Clear"), true, "names in any case")
ok = Test.callServerExport("americasm-devtools", "SetWeather", 1, "snowstorm")
Test.assertEq(ok, false, "unknown weather")

Test.assertEq(Test.callClientExport("americasm-devtools", "Describe", { a = 1 }), '{"a":1}', "tables as JSON")
Test.assertEq(Test.callClientExport("americasm-devtools", "Describe", "x"), '"x"', "strings quoted")
Test.assertEq(Test.callClientExport("americasm-devtools", "Describe", nil), "nil", "nil")
