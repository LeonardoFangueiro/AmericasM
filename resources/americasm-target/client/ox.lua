-- ox_target exports (scripts call exports.ox_target:...).

exports("addSphereZone", function(data)
    return Target.addZone("sphere", data)
end)

exports("addBoxZone", function(data)
    return Target.addZone("box", data)
end)

exports("addPolyZone", function(data)
    return Target.addZone("poly", data)
end)

exports("removeZone", function(id)
    return Target.removeZone(id)
end)

exports("zoneExists", function(id)
    return Target.findZone(id) ~= nil
end)

exports("addLocalEntity", function(entities, options)
    for _, e in ipairs(Target.list(entities)) do
        local key = Target.keyOf(e)
        local le = Target.localEntities[key] or { entity = e, options = {} }
        Target.append(le.options, options)
        Target.localEntities[key] = le
    end
end)

exports("removeLocalEntity", function(entities, optionNames)
    for _, e in ipairs(Target.list(entities)) do
        local key = Target.keyOf(e)
        local le = Target.localEntities[key]
        if le then
            le.options = Target.dropOptions(le.options, optionNames)
            if #le.options == 0 then
                Target.localEntities[key] = nil
            end
        end
    end
end)

exports("addEntity", function(netIds, options)
    for _, n in ipairs(Target.list(netIds)) do
        Target.netEntities[n] = Target.append(Target.netEntities[n] or {}, options)
    end
end)

exports("removeEntity", function(netIds, optionNames)
    for _, n in ipairs(Target.list(netIds)) do
        if Target.netEntities[n] then
            local left = Target.dropOptions(Target.netEntities[n], optionNames)
            Target.netEntities[n] = #left > 0 and left or nil
        end
    end
end)

exports("addModel", function(models, options)
    for _, m in ipairs(Target.list(models)) do
        local key = Target.modelKey(m)
        Target.models[key] = Target.append(Target.models[key] or {}, options)
    end
end)

exports("removeModel", function(models, optionNames)
    for _, m in ipairs(Target.list(models)) do
        local key = Target.modelKey(m)
        if Target.models[key] then
            local left = Target.dropOptions(Target.models[key], optionNames)
            Target.models[key] = #left > 0 and left or nil
        end
    end
end)

for _, kind in ipairs({ "Ped", "Vehicle", "Object", "Player" }) do
    local key = kind:lower()
    exports("addGlobal" .. kind, function(options)
        Target.append(Target.entityOptions[key], options)
    end)
    exports("removeGlobal" .. kind, function(optionNames)
        Target.entityOptions[key] = Target.dropOptions(Target.entityOptions[key], optionNames)
    end)
end

exports("disableTargeting", function(state)
    Target.disabled = state == true
    if Target.disabled and lib.target.isOpen() then
        lib.target._handleNuiClose()
    end
end)

exports("isActive", function()
    return lib.target.isOpen() == true
end)
