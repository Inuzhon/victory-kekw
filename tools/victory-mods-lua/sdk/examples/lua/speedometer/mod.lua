-- speedometer: shows the speed of the vehicle the player is in.
-- It only reads the game.

local text

-- Ten readings a second are plenty, and each new text is one overlay upload.
vi.every(100, function(vi)
    text = nil
    local ped = vi.player_ped()
    if not ped or not vi.natives.IS_PED_IN_ANY_VEHICLE(ped) then
        return
    end
    local vehicle = vi.natives.GET_VEHICLE_PED_IS_USING(ped)
    if not vehicle then
        return
    end
    -- GET_ENTITY_SPEED is in metres per second.
    local speed = vi.natives.GET_ENTITY_SPEED(vehicle)
    text = string.format("%3.0f km/h", speed * 3.6)
end)

return function(vi)
    if text then
        local width, height = vi.display_size()
        vi.draw_text((width or 1280) - 220, (height or 720) - 80, text, 0xFFE060FF)
    end
end
