-- Welcome card content. Server owners override the text with convars in server.cfg / server.toml:
--   set amwelcome_title "Night City Drift"
--   set amwelcome_message "Drift events every evening. Ask staff in chat."
--   set amwelcome_rules "Be respectful|No cheating|English in global chat"
--   set amwelcome_link "discord.gg/example"
--   set amwelcome_version "2"      -- bump to show the card again to everyone
--   set amwelcome_enabled "false"  -- turn the card off

WelcomeConfig = {
    title = "Welcome",
    message = "This server runs on AmericasM. These keys get you started. The rest depends on the server's game mode.",
    -- Delay after the player is in the world (and done with the character creator) before showing.
    showDelayMs = 2500,
    -- Each key is listed only when its resource runs (resource = nil means always).
    keys = {
        { key = "T", label = "Chat", resource = "americasm-core-ui" },
        { key = "Tab", label = "Weapon wheel (hold)", resource = "americasm-weaponwheel" },
        { key = "F5", label = "Emote wheel", resource = "americasm-emotes" },
        { key = "F6", label = "Photo mode" },
        { key = "Z", label = "Players (hold)" },
        { key = "F2", label = "Freeroam menu", resource = "americasm-freeroam-template" },
        { key = "I", label = "Inventory", resource = "americasm-inventory" },
        { key = "F8", label = "Console" },
    },
}

-- Splits "a|b|c" into a list of trimmed, non-empty strings (at most 8, 160 characters each).
function SplitWelcomeList(raw)
    local out = {}
    if type(raw) ~= "string" then
        return out
    end
    for part in string.gmatch(raw, "[^|]+") do
        local item = string.gsub(string.gsub(part, "^%s+", ""), "%s+$", "")
        if item ~= "" and #out < 8 then
            out[#out + 1] = string.sub(item, 1, 160)
        end
    end
    return out
end
