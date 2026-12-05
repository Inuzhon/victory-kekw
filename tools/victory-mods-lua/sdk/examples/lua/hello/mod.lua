-- hello: logs the player's position once a second and keeps one line of
-- text on screen. It only reads the game, so it needs no settings.

local line = "hello from Lua"

-- vi.every runs a function every so many game milliseconds.
vi.every(1000, function(vi)
    local ped = vi.player_ped()
    if not ped then
        line = "hello from Lua (no player yet)"
        return
    end
    -- Positions are vec3 values with x, y and z fields.
    local position = vi.natives.GET_ENTITY_COORDS(ped)
    line = string.format("X %.1f  Y %.1f  Z %.1f", position.x, position.y, position.z)
    vi.log(line)
end)

-- The function the file returns runs every game frame. Text is drawn for
-- one frame at a time, so draw it every frame you want it shown.
return function(vi)
    vi.draw_text(24, 24, line)
end
