-- Checks of the zone math (`americasm-cli test resources/americasm-polyzone`).
exports("SelfTest", function()
    local checks, failures = 0, {}
    local function check(ok, what)
        checks = checks + 1
        if not ok then
            failures[#failures + 1] = what
        end
    end
    local function v(x, y, z) return { x = x, y = y, z = z } end

    local poly = PolyZone:Create({ v(0, 0), v(10, 0), v(10, 10), v(0, 10) }, { name = "square", minZ = 0, maxZ = 5 })
    check(poly:isPointInside(v(5, 5, 1)), "inside the square")
    check(not poly:isPointInside(v(11, 5, 1)), "right of the square")
    check(not poly:isPointInside(v(5, 5, 9)), "above maxZ")
    check(poly:isPointInside(v(5, 5)), "no z: only x and y count")
    local l = PolyZone:Create({ v(0, 0), v(10, 0), v(10, 2), v(2, 2), v(2, 10), v(0, 10) })
    check(l:isPointInside(v(1, 8)) and not l:isPointInside(v(5, 5)), "concave polygon")

    local box = BoxZone:Create(v(0, 0, 0), 4.0, 2.0, { name = "box", heading = 0, minZ = -1, maxZ = 1 })
    check(box:isPointInside(v(0.9, 1.9, 0)) and not box:isPointInside(v(1.1, 0, 0)), "box: width on x, length on y")
    local turned = BoxZone:Create(v(0, 0, 0), 4.0, 2.0, { heading = 90 })
    check(turned:isPointInside(v(1.9, 0.9, 0)) and not turned:isPointInside(v(0, 1.9, 0)), "box turned 90 degrees")

    local circle = CircleZone:Create(v(0, 0, 0), 3.0, { useZ = false })
    check(circle:isPointInside(v(2, 2, 50)) and not circle:isPointInside(v(3, 3, 0)), "circle ignores z without useZ")
    local sphere = CircleZone:Create(v(0, 0, 0), 3.0, { useZ = true })
    check(not sphere:isPointInside(v(0, 0, 5)), "circle with useZ is a sphere")

    local combo = ComboZone:Create({ box, circle }, { name = "combo" })
    local inside, zone = combo:isPointInside(v(0, 0, 0))
    check(inside and zone == box, "combo reports the first zone")
    local _, all = combo:isPointInsideExhaustive(v(0, 0, 0))
    check(#all == 2, "combo exhaustive")
    check(combo:RemoveZone("box") == box and #combo.zones == 1, "combo remove by name")

    poly:destroy()
    check(not poly:isPointInside(v(5, 5, 1)), "destroyed zone is never inside")
    box:setPaused(true)
    check(box:isPaused(), "pause")
    return { ok = #failures == 0, checks = checks, failures = failures }
end)
