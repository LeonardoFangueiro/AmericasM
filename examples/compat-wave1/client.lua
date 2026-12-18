-- /cw cam : a script camera 6 m in front of you, looking at you, for 5 seconds, then back.
-- /cw car : engine and gear of the car you sit in, printed every second for 10 seconds.
-- Results go to chat and the F8 console, so a screenshot shows what the natives returned.

local function say(msg)
    print('[compat-wave1] ' .. msg)
    TriggerEvent('chat:addMessage', { args = { 'compat-wave1', msg } })
end

local function fmt(v)
    if v == nil then
        return 'nil'
    end
    if type(v) == 'table' or type(v) == 'vector3' then
        return ('(%.2f, %.2f, %.2f)'):format(v.x or 0.0, v.y or 0.0, v.z or 0.0)
    end
    return tostring(v)
end

local function camTest()
    local ped = PlayerPedId()
    local pos = GetEntityCoords(ped)
    local heading = math.rad(GetEntityHeading(ped))
    local camPos = vector3(pos.x - math.sin(heading) * 6.0, pos.y + math.cos(heading) * 6.0, pos.z + 1.5)
    local cam = CreateCamWithParams('DEFAULT_SCRIPTED_CAMERA', camPos.x, camPos.y, camPos.z, 0.0, 0.0, 0.0, 50.0, false, 2)
    say(('CreateCamWithParams -> %s, DoesCamExist %s'):format(fmt(cam), fmt(DoesCamExist(cam))))
    if not cam or cam == 0 then
        say('no camera: is the script_cameras convar off?')
        return
    end
    PointCamAtCoord(cam, pos.x, pos.y, pos.z + 0.6)
    SetCamActive(cam, true)
    RenderScriptCams(true, true, 800, true, false, 0)
    Wait(1000)
    say(('GetCamCoord %s, GetCamRot %s, GetCamFov %s'):format(fmt(GetCamCoord(cam)), fmt(GetCamRot(cam, 2)), fmt(GetCamFov(cam))))
    say('Turning the camera with SetCamRot(0, 0, 90)...')
    SetCamRot(cam, 0.0, 0.0, 90.0, 2)
    Wait(1500)
    say(('GetCamRot after SetCamRot %s (degrees if it reads 90)'):format(fmt(GetCamRot(cam, 2))))
    local cam2 = CreateCam('DEFAULT_SCRIPTED_CAMERA', false)
    say(('CreateCam -> %s'):format(fmt(cam2)))
    if cam2 and cam2 ~= 0 then
        DestroyCam(cam2, false)
    end
    Wait(2500)
    RenderScriptCams(false, true, 800, true, false, 0)
    DestroyCam(cam, false)
    say(('Done; DoesCamExist after DestroyCam %s'):format(fmt(DoesCamExist(cam))))
end

local function carTest()
    local ped = PlayerPedId()
    local veh = GetVehiclePedIsIn(ped, false)
    if veh == 0 then
        say('sit in a car first')
        return
    end
    for _ = 1, 10 do
        say(('engine running %s, gear %s, plate %s'):format(
            fmt(GetIsVehicleEngineRunning(veh)), fmt(GetVehicleCurrentGear(veh)), fmt(GetVehicleNumberPlateText(veh))))
        Wait(1000)
    end
end

RegisterCommand('cw', function(_, args)
    local what = args[1] or ''
    if what == 'cam' then
        CreateThread(camTest)
    elseif what == 'car' then
        CreateThread(carTest)
    else
        say('usage: /cw cam | /cw car')
    end
end, false)
