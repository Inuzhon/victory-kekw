-- selftest: checks the Lua host against the running game and writes one
-- log line per check, each starting with SELFTEST, then
-- "SELFTEST DONE passed/total". It waits for the player's ped, runs once and
-- afterwards keeps the result on screen. It changes nothing unless the
-- runtime was started with VI_COMPANION_MUTATION=1, and then only writes the
-- player's health back to the value it just read.

local passed, total = 0, 0
local finished = false
local summary = "SELFTEST waiting for the player"
local last_wait

local function check(vi, name, body)
    total = total + 1
    local ok, result, detail = pcall(body)
    if not ok then
        -- pcall gives the error text as its second value.
        result, detail = false, result
    end
    if result then
        passed = passed + 1
    end
    local text = "SELFTEST " .. (result and "PASS " or "FAIL ") .. name
    if detail ~= nil then
        text = text .. " - " .. tostring(detail)
    end
    vi.log(text)
end

-- A native by name, or an error that says it is missing.
local function native(vi, name)
    local fn = vi.natives[name]
    if not fn then
        error(name .. " is not available on this build", 0)
    end
    return fn
end

local function is_integer(value)
    return math.type(value) == "integer"
end

local function is_float(value)
    return type(value) == "number" and value == value
end

local function run(vi)
    local ped = vi.player_ped()

    check(vi, "host", function()
        local host = vi.host
        return type(host.name) == "string" and type(host.capabilities.overlay) == "boolean",
            string.format("%s %s, %d natives verified, changes %s", host.name, host.version,
                host.verified_natives, vi.mutation and "allowed" or "refused")
    end)

    check(vi, "joaat", function()
        local hash = vi.joaat("adder")
        return hash == 0xB779A091 and vi.joaat("ADDER") == hash, string.format("0x%08X", hash)
    end)

    check(vi, "entity result (PLAYER_PED_ID)", function()
        local value = native(vi, "PLAYER_PED_ID")()
        return type(value) == "userdata" and value == ped, tostring(value)
    end)

    check(vi, "boolean result (DOES_ENTITY_EXIST)", function()
        local value = native(vi, "DOES_ENTITY_EXIST")(ped)
        return value == true, tostring(value)
    end)

    local position
    check(vi, "position result (GET_ENTITY_COORDS)", function()
        position = native(vi, "GET_ENTITY_COORDS")(ped)
        return is_float(position.x) and is_float(position.y) and is_float(position.z),
            tostring(position)
    end)

    check(vi, "vector result (GET_ENTITY_VELOCITY)", function()
        local velocity = native(vi, "GET_ENTITY_VELOCITY")(ped)
        return is_float(velocity.x) and is_float(velocity.y) and is_float(velocity.z),
            tostring(velocity)
    end)

    check(vi, "vec3 math", function()
        local ahead = position + vec3(3, 4, 0)
        local step = ahead - position
        return math.abs(position:distance(ahead) - 5) < 1e-6 and math.abs(step.z) < 1e-6,
            tostring(ahead)
    end)

    check(vi, "json and msgpack", function()
        local saved = { position = position, health = 100, tags = json.array() }
        local text = json.encode(saved)
        local back = json.decode(text)
        local packed = msgpack.decode(msgpack.encode(saved))
        return back.health == 100 and #back.tags == 0 and packed.position.x == position.x,
            #text .. " bytes of JSON"
    end)

    check(vi, "float result (GET_ENTITY_HEADING)", function()
        local value = native(vi, "GET_ENTITY_HEADING")(ped)
        return is_float(value) and value >= -360 and value <= 360, string.format("%.2f", value)
    end)

    local health
    check(vi, "integer result (GET_ENTITY_HEALTH)", function()
        health = native(vi, "GET_ENTITY_HEALTH")(ped)
        return is_integer(health), tostring(health)
    end)

    check(vi, "model result (GET_ENTITY_MODEL)", function()
        local value = native(vi, "GET_ENTITY_MODEL")(ped)
        return is_integer(value) and value > 0 and value <= 0xFFFFFFFF, string.format("0x%08X", value)
    end)

    check(vi, "hash result (GET_HASH_OF_THIS_SCRIPT_NAME)", function()
        local value = native(vi, "GET_HASH_OF_THIS_SCRIPT_NAME")()
        return is_integer(value) and value >= 0 and value <= 0xFFFFFFFF, string.format("0x%08X", value)
    end)

    check(vi, "unsigned result (GET_GAME_TIMER)", function()
        local value = native(vi, "GET_GAME_TIMER")()
        return is_integer(value) and value >= 0,
            string.format("%d (tick timer %d)", value, vi.game_timer())
    end)

    local project = vi.natives.GET_SCREEN_COORD_FROM_WORLD_COORD
    if project then
        check(vi, "position argument (GET_SCREEN_COORD_FROM_WORLD_COORD)", function()
            local x, y = project(position)
            if x == nil then
                return y == nil, "off screen"
            end
            return is_float(x) and is_float(y), string.format("%.3f %.3f", x, y)
        end)
    else
        -- The Xbox 1.0.2.1 catalog lists projection but has no verified wrapper for it.
        check(vi, "unavailable projection is refused", function()
            local name = "GET_SCREEN_COORD_FROM_WORLD_COORD"
            local ok, message = pcall(vi.invoke, name, position)
            return type(vi.signature(name)) == "string" and not ok, message
        end)
    end

    check(vi, "vi.invoke by name", function()
        local value = vi.invoke("GET_ENTITY_HEALTH", ped)
        return is_integer(value), tostring(value)
    end)

    check(vi, "vi.invoke by hash", function()
        local value = vi.invoke(0x582C0998B0981713)
        return is_integer(value), "GET_GAME_TIMER " .. tostring(value)
    end)

    check(vi, "lower-case name (vi.get_entity_heading)", function()
        local value = vi.get_entity_heading(ped)
        return is_float(value), string.format("%.2f", value)
    end)

    check(vi, "unknown native is absent", function()
        local ok, message = pcall(vi.invoke, "NOT_A_NATIVE")
        return vi.natives.NOT_A_NATIVE == nil and not ok, message
    end)

    check(vi, "wrong argument is refused", function()
        local ok, message = pcall(native(vi, "GET_ENTITY_COORDS"), 42)
        return not ok, message
    end)

    check(vi, "deliberate error is caught", function()
        local ok, message = pcall(error, "deliberate")
        return not ok and tostring(message):find("deliberate", 1, true) ~= nil, message
    end)

    check(vi, "state-changing native (SET_ENTITY_HEALTH)", function()
        local set = native(vi, "SET_ENTITY_HEALTH")
        if vi.mutation then
            set(ped, health)
            return true, "changes allowed; wrote back the health it read"
        end
        local ok, message = pcall(set, ped, health)
        return not ok and tostring(message):find("VI_COMPANION_MUTATION", 1, true) ~= nil,
            "refused: " .. tostring(message)
    end)

    check(vi, "keyboard (vi.key_down)", function()
        local value = vi.key_down(vi.keys.F6)
        return type(value) == "boolean", "F6 " .. (value and "down" or "up")
    end)

    check(vi, "overlay text (vi.draw_text)", function()
        local drawn = vi.draw_text(24, 96, "SELFTEST overlay check")
        local width, height = vi.display_size()
        return drawn == vi.host.capabilities.overlay,
            (drawn and "drawn; look for the text on screen" or "this runtime draws no overlays")
                .. string.format(", display %s x %s", tostring(width), tostring(height))
    end)

    summary = string.format("SELFTEST DONE %d/%d", passed, total)
    vi.log(summary)
end

return function(vi)
    if not finished then
        -- Wait for a player, unless the build cannot even ask for one.
        local can_ask = vi.natives.PLAYER_PED_ID ~= nil
        local ped = can_ask and vi.player_ped()
        local exists = ped
            and (not vi.natives.DOES_ENTITY_EXIST or vi.natives.DOES_ENTITY_EXIST(ped))
        if can_ask and not exists then
            local now = vi.game_timer()
            if not last_wait or (now - last_wait) % 4294967296 >= 5000 then
                last_wait = now
                vi.log("SELFTEST WAITING for the player ped")
            end
        else
            finished = true
            run(vi)
        end
    end
    vi.draw_text(24, 132, summary, passed == total and 0x80FF80FF or 0xFF8080FF)
end
