-- Headless checks for the emote wheel (`americasm-cli test resources/americasm-emotes`).

Test.connectPlayer(3, "Wheel Tester")
Test.advanceTicks(2)

local emotes = Test.callClientExport("americasm-emotes", "GetEmotes")
Test.assert(type(emotes) == "table" and #emotes == 8, "eight emotes fill the wheel")
local ids = {}
for _, e in ipairs(emotes) do
    Test.assert(type(e.id) == "string" and type(e.dict) == "string" and type(e.clip) == "string", "emote fields")
    Test.assert(ids[e.id] == nil, "emote ids are unique")
    ids[e.id] = true
end

Test.assert(Test.callClientExport("americasm-emotes", "OpenWheel") == true, "wheel opens")
Test.assert(Test.callClientExport("americasm-emotes", "CloseWheel") == true, "wheel closes")
Test.assert(Test.callClientExport("americasm-emotes", "PlayEmoteById", "wave") == true, "known emote plays")
Test.assert(Test.callClientExport("americasm-emotes", "PlayEmoteById", "not-an-emote") == false, "unknown emote refused")

-- Favourites fill the wheel; typed names find emotes.
local favs = Test.callClientExport("americasm-emotes", "GetFavourites")
Test.assertEq(#favs, 8, "the first eight emotes are the default favourites")
Test.assertEq(Test.callClientExport("americasm-emotes", "SetFavourite", "wave", true), false, "already a favourite")
Test.assertEq(Test.callClientExport("americasm-emotes", "SetFavourite", "wave", false), true, "remove a favourite")
Test.assertEq(#Test.callClientExport("americasm-emotes", "GetFavourites"), 7, "seven left")
Test.assertEq(Test.callClientExport("americasm-emotes", "SetFavourite", "nope", true), false, "unknown id refused")
Test.assertEq(Test.callClientExport("americasm-emotes", "SetFavourite", "wave", true), true, "add it back")
Test.assertEq(Test.callClientExport("americasm-emotes", "GetFavourites")[8], "wave", "added at the end")

Test.assertEq(Test.callClientExport("americasm-emotes", "SearchEmote", "Thumbs up"), "thumbsup", "label finds it")
Test.assertEq(Test.callClientExport("americasm-emotes", "SearchEmote", "thu"), "thumbsup", "a unique start finds it")
Test.assertEq(Test.callClientExport("americasm-emotes", "SearchEmote", "SALUTE"), "salute", "case does not matter")
Test.assertEq(Test.callClientExport("americasm-emotes", "SearchEmote", "zzz"), nil, "no match")
