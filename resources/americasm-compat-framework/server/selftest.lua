-- americasm-compat-framework: headless self-check of the ESX-style and QBCore-style objects
-- (`americasm-cli test resources/americasm-compat-framework`). Runs against a connected player.

exports("SelfTest", function(src)
    src = tonumber(src)
    local checks, failures = 0, {}
    local function check(cond, label)
        checks = checks + 1
        if not cond then
            failures[#failures + 1] = label
        end
    end

    check(exports["es_extended"]:getSharedObject() == ESX, "exports['es_extended']:getSharedObject() is ESX")
    check(exports.es_extended.getSharedObject() == ESX, "exports.es_extended.getSharedObject() is ESX")
    check(exports["qb-core"]:GetCoreObject() == QBCore, "exports['qb-core']:GetCoreObject() is QBCore")
    local legacy
    TriggerEvent("esx:getSharedObject", function(obj)
        legacy = obj
    end)
    check(legacy == ESX, "legacy esx:getSharedObject event")

    local x = ESX.GetPlayerFromId(src)
    check(x ~= nil, "ESX.GetPlayerFromId returns an xPlayer")
    if x ~= nil then
        check(type(x.identifier) == "string" and x.identifier ~= "", "xPlayer.identifier")
        local cash = x.getMoney()
        check(x.addMoney(250) and x.getMoney() == cash + 250, "xPlayer.addMoney")
        check(x.removeMoney(50) and x.getMoney() == cash + 200, "xPlayer.removeMoney")
        check(not x.removeMoney(10 ^ 12), "xPlayer.removeMoney rejects overdraft")
        local bank = x.getAccount("bank").money
        check(x.addAccountMoney("bank", 1000) and x.getAccount("bank").money == bank + 1000, "xPlayer.addAccountMoney")
        check(x.setJob("police", 2) and x.getJob().name == "police" and x.job.grade == 2, "xPlayer.setJob")
        check(x.addInventoryItem("bread", 3) and x.getInventoryItem("bread").count == 3, "xPlayer.addInventoryItem")
        check(x.removeInventoryItem("bread", 1) and x.getInventoryItem("bread").count == 2, "xPlayer.removeInventoryItem")
        check(not x.removeInventoryItem("bread", 99), "xPlayer.removeInventoryItem rejects missing items")
        check(x.set("level", 4) and x.get("level") == 4, "xPlayer.set/get metadata")
    end

    local found = false
    for _, id in ipairs(ESX.GetPlayers()) do
        if id == src then
            found = true
        end
    end
    check(found, "ESX.GetPlayers lists the player")
    check(#ESX.GetExtendedPlayers("job", "police") >= 1, "ESX.GetExtendedPlayers filters by job")

    local p = QBCore.Functions.GetPlayer(src)
    check(p ~= nil, "QBCore.Functions.GetPlayer returns a Player")
    if p ~= nil then
        check(p.PlayerData.job.name == "police" and p.PlayerData.job.grade.level == 2, "PlayerData.job")
        local qcash = p.Functions.GetMoney("cash")
        check(p.Functions.AddMoney("cash", 100) and p.PlayerData.money.cash == qcash + 100, "Player.Functions.AddMoney")
        check(p.Functions.RemoveMoney("bank", 10) , "Player.Functions.RemoveMoney")
        check(p.Functions.AddItem("water", 2) and p.Functions.GetItemByName("water").amount == 2, "Player.Functions.AddItem")
        check(p.Functions.SetJob("mechanic", 1) and p.PlayerData.job.name == "mechanic", "Player.Functions.SetJob")
        check(p.Functions.SetMetaData("hunger", 80) and p.Functions.GetMetaData("hunger") == 80, "Player.Functions.SetMetaData")
    end

    local qbx_ = exports.qbx_core
    local qp = qbx_:GetPlayer(src)
    check(qp ~= nil and qp.PlayerData.source == src, "exports.qbx_core:GetPlayer returns a Player")
    check(exports.qbx_core.GetPlayer(src) ~= nil, "exports.qbx_core.GetPlayer (dot call)")
    check(qbx_:HasGroup(src, "mechanic") == true, "qbx HasGroup by name")
    check(qbx_:HasGroup(src, { mechanic = 1 }) == true and qbx_:HasGroup(src, { mechanic = 3 }) == false,
        "qbx HasGroup by minimum grade")
    check(qbx_:GetGroups(src).mechanic == 1, "qbx GetGroups")
    local qcash2 = qbx_:GetMoney(src, "cash")
    check(qbx_:AddMoney(src, "cash", 5, "test") and qbx_:GetMoney(src, "cash") == qcash2 + 5, "qbx AddMoney")
    check(qbx_:SetJobDuty(src, true) and select(1, qbx_:GetDutyCountJob("mechanic")) >= 1, "qbx SetJobDuty / GetDutyCountJob")
    check(qbx_:SetMetadata(src, "stress", 10) and qbx_:GetMetadata(src, "stress") == 10, "qbx SetMetadata/GetMetadata")
    local ident = qp and qp.PlayerData.citizenid
    check(ident ~= nil and qbx_:GetSource(ident) == src, "qbx GetSource by citizenid")
    check(ident ~= nil and qbx_:AddMoney(ident, "bank", 1) == true, "qbx AddMoney by citizenid")
    check(qbx_:AddPlayerToJob(src, "police", 3) and qbx_:HasPrimaryGroup(src, "police"), "qbx AddPlayerToJob")
    check(qbx_:RemovePlayerFromJob(src, "police") and not qbx_:HasGroup(src, "police"), "qbx RemovePlayerFromJob")
    qbx_:CreateUseableItem("qbx_test_item", function() end)
    check(type(qbx_:CanUseItem("qbx_test_item")) == "function", "qbx CreateUseableItem / CanUseItem")
    check(qbx.string.trim("  a b ") == "a b" and qbx.math.round(1.256, 2) == 1.26, "qbx string/math helpers")
    check(#qbx.generateRandomPlate("11AA^X...") == 8, "qbx.generateRandomPlate")
    check(qbx.table.size({ a = 1, b = 2 }) == 2 and qbx.array.contains({ 1, 2 }, 2), "qbx table/array helpers")

    check(type(ESX.RegisterServerCallback) == "function", "ESX.RegisterServerCallback exists")
    check(type(QBCore.Functions.CreateCallback) == "function", "QBCore.Functions.CreateCallback exists")

    Locales["en"] = { hello = "hello %s", money = "you have $%d" }
    check(_U("hello", "bob") == "Hello bob", "_U formats and capitalises")
    check(Translate("money", 5) == "you have $5", "Translate formats")
    local lang = Locale:new({ phrases = { shop = { buy = "Bought %{item} for %{price}" } }, warnOnMissing = false })
    check(lang:t("shop.buy", { item = "bread", price = 5 }) == "Bought bread for 5", "Locale:t substitutes")
    check(lang:t("missing.key") == "missing.key", "Locale:t returns the key when missing")

    return { ok = #failures == 0, checks = checks, failures = failures }
end)
