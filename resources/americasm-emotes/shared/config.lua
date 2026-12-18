-- Emote wheel catalogue. `dict` is the engine clip set key and `clip` the clip hash (joaat of the
-- lowercase clip name), both passed to PlayEmote and synced to nearby players. `flags`: 0 = play once and hold,
-- 0x8000 = play once then blend out, 0x20 = loop, 0x200000 = upper body only (for gestures taken
-- from seated clip sets). `category` places it in the /emotes menu.

EmotesConfig = {
    -- Default key; players can rebind it in the key settings. Not F7: the game host switches
    -- first-person view on F7 (and F9/F10 are its panel and settings).
    key = "F5",
    -- Up to 8 favourites fill the wheel; players change them in /emotes. The default favourites are
    -- the first 8 emotes below.
    maxFavourites = 8,
    -- Category order in the /emotes menu; an emote's `category` is one of these ids.
    categories = {
        { id = "greetings", label = "Greetings" },
        { id = "gestures", label = "Gestures" },
        { id = "dances", label = "Dances" },
        { id = "sitting", label = "Sitting" },
        { id = "standing", label = "Standing and leaning" },
    },
    emotes = {
        { id = "wave", category = "greetings", label = "Wave", dict = "0xD90B970A", clip = "0xC6E5A1DB", flags = 0x208000 },
        { id = "cheer", category = "gestures", label = "Cheer", dict = "0x5A344185", clip = "0xAB96B1DD", flags = 0x208000 },
        { id = "salute", category = "greetings", label = "Salute", dict = "0x2268B225", clip = "0xE9A64B46", flags = 0x208000 },
        { id = "thumbsup", category = "gestures", label = "Thumbs up", dict = "0x612F7A50", clip = "0xE6D1046F", flags = 0x8000 },
        { id = "dance", category = "dances", label = "Dance", dict = "0xB2946A75", clip = "0xFB769F36", flags = 0x8000 },
        { id = "crossarms", category = "standing", label = "Cross arms", dict = "0x4DD6436A", clip = "0xCD26EAEC", flags = 0 },
        { id = "facepalm", category = "gestures", label = "Facepalm", dict = "0xD90B970A", clip = "0xD5E6C3FD", flags = 0x208000 },
        { id = "sit", category = "sitting", label = "Sit", dict = "0x3E9DFD22", clip = "0xF3AB09F8", flags = 0 },
    },
}

function FindEmote(id)
    if type(id) ~= "string" then
        return nil
    end
    for i = 1, #EmotesConfig.emotes do
        if EmotesConfig.emotes[i].id == id then
            return EmotesConfig.emotes[i]
        end
    end
    return nil
end

-- Finds an emote by what a player typed: its id, its label, or the start of either when only one
-- emote starts that way ("/e thu" plays Thumbs up).
function SearchEmote(query)
    if type(query) ~= "string" or query == "" then
        return nil
    end
    local q = string.lower(query)
    local exact = FindEmote(q)
    if exact ~= nil then
        return exact
    end
    local found = nil
    for i = 1, #EmotesConfig.emotes do
        local e = EmotesConfig.emotes[i]
        local label = string.lower(e.label)
        if label == q then
            return e
        end
        if string.sub(e.id, 1, #q) == q or string.sub(label, 1, #q) == q then
            if found ~= nil and found ~= e then
                return nil
            end
            found = e
        end
    end
    return found
end

-- Every emote whose id or label contains the text, in catalogue order.
function MatchEmotes(text)
    local q = string.lower(tostring(text or ""))
    local out = {}
    for i = 1, #EmotesConfig.emotes do
        local e = EmotesConfig.emotes[i]
        if q == "" or string.find(e.id, q, 1, true) or string.find(string.lower(e.label), q, 1, true) then
            out[#out + 1] = e
        end
    end
    return out
end
