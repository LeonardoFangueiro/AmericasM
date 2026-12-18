# compat-wave1

An in-game check for the FiveM natives AmericasM 4.0 maps without its own code: script cameras
(`CreateCam`, `CreateCamWithParams`, `SetCamRot`, `PointCamAtCoord`, `RenderScriptCams`,
`DestroyCam`) and car state (`GetIsVehicleEngineRunning`, `GetVehicleCurrentGear`).

It is written as a FiveM resource (`fxmanifest.lua`), so it also checks the manifest
conversion. Copy the folder into `resources/`, start it with `ensure compat-wave1` and the
FiveM compatibility layer running, then type `/cw cam` or `/cw car` in game.
