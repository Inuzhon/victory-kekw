-- heal-key: press F6 to fill the player's health.
-- Healing changes the game, so start the runtime with VI_COMPANION_MUTATION=1.

local KEY = vi.keys.F6
local message, message_until = nil, 0

local function say(vi, text)
    vi.log(text)
    message, message_until = text, vi.game_timer() + 3000
end

return function(vi)
    -- key_pressed is true once per press, however long the key is held.
    if vi.key_pressed(KEY) then
        local ped = vi.player_ped()
        if not vi.mutation then
            say(vi, "Healing needs VI_COMPANION_MUTATION=1")
        elseif not ped then
            say(vi, "No player to heal yet")
        else
            local max = vi.natives.GET_ENTITY_MAX_HEALTH(ped)
            vi.natives.SET_ENTITY_HEALTH(ped, max)
            say(vi, "Healed to " .. max)
        end
    end
    if message and vi.game_timer() < message_until then
        vi.draw_text(24, 60, message)
    end
end
