-- Permission checks and server actions of the player menu.
Test.connectPlayer(2, "Menu Tester")
Test.connectPlayer(5, "Other Player")
Test.advanceTicks(2)

local allowed = Test.callServerExport("americasm-playermenu", "GetAllowed", 2)
Test.assert(allowed["players.list"] == true and allowed["vehicles.spawn"] == true, "everyone gets the list and vehicles")
Test.assert(allowed["players.kick"] == nil and allowed["world.weather"] == nil, "staff actions need an ACE permission")

local list = Test.callServerExport("americasm-playermenu", "Act", 2, "players.list", {})
Test.assert(list.ok and #list.data == 2 and list.data[1].id == 2 and list.data[1].self, "players.list")

local kick = Test.callServerExport("americasm-playermenu", "Act", 2, "players.kick", { 5, "bye" })
Test.assert(kick.ok == false and kick.message:find("permission"), "kick refused without permission")

local weather = Test.callServerExport("americasm-playermenu", "Act", 2, "world.weather", { "RAIN" })
Test.assert(weather.ok == false, "weather refused without permission")

local unknown = Test.callServerExport("americasm-playermenu", "Act", 2, "os.execute", {})
Test.assert(unknown.ok == false and unknown.message == "Unknown action.", "unknown actions are refused")

local models = Test.callServerExport("americasm-playermenu", "Act", 2, "vehicles.spawn", {})
Test.assert(models.ok and #models.data > 5 and models.data[1].label ~= nil, "vehicle list")
