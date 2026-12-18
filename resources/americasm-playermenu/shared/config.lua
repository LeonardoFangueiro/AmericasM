-- americasm-playermenu settings. Each action needs the ACE permission `menu.<action>`
-- (for example `menu.players.kick`), its section (`menu.players`) or `menu.all`.
-- server.cfg examples:
--   add_ace group.admin menu.all allow
--   add_ace builtin.everyone menu.vehicles allow
-- Actions listed in `everyone` are allowed for every player without an ACE line.

PlayerMenuConfig = {
    key = "M",
    everyone = {
        ["players.list"] = true,
        ["vehicles.spawn"] = true, -- the same as /veh, which every player has
    },
    actions = {
        "players.list", "players.goto", "players.bring", "players.message", "players.kick",
        "vehicles.spawn",
        "world.time", "world.freeze", "world.weather",
        "self.heal", "self.teleport",
    },
    weathers = { "EXTRASUNNY", "CLEAR", "CLOUDS", "OVERCAST", "RAIN", "THUNDER", "CLEARING", "FOGGY", "SMOG", "SNOWLIGHT" },
    maxCoord = 16000.0,
    maxMessage = 200,
    maxReason = 120,
}
