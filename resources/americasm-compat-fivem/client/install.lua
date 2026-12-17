-- Installs FiveM-style globals into the importing resource's client VM.
-- Resources converted from fxmanifest.lua import this after the shared and client compat files,
-- so `PlayerPedId`, `GetEntityCoords`, `json`, `vector3`... exist before their own scripts run.
-- Native AmericasM globals are never replaced (see Compat.InstallGlobals).

if type(Compat) == "table" and type(Compat.InstallGlobals) == "function" then
    Compat.InstallGlobals()
end

if type(Compat) == "table" and type(Compat.InstallCfxLua) == "function" then
    Compat.InstallCfxLua()
end
