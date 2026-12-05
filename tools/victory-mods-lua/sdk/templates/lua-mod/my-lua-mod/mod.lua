-- my-lua-mod: press F5 to remember where you stand, then watch the distance
-- back to that spot. It only reads the game, so it needs no settings.

local distance = require("lib.distance")

local saved -- a vec3, once F5 has been pressed

return function(vi)
    if vi.key_pressed(vi.keys.F5) then
        local ped = vi.player_ped()
        if ped then
            saved = vi.natives.GET_ENTITY_COORDS(ped)
            vi.log("saved " .. tostring(saved) .. " as " .. json.encode(saved))
        end
    end
    if saved then
        local metres = distance.from_player(vi, saved)
        if metres then
            vi.draw_text(24, 24, string.format("%.1f m from the saved spot", metres))
        end
    end
end
