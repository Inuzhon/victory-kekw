-- A module: mod.lua loads it with require("lib.distance").

local M = {}

-- The distance from the player's ped to a point, or nil without a player.
function M.from_player(vi, point)
    local ped = vi.player_ped()
    if not ped then
        return nil
    end
    return vi.natives.GET_ENTITY_COORDS(ped):distance(point)
end

return M
