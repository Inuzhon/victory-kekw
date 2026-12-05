-- Runs once in every mod's state, before the mod's own file. Receives `vi`
-- and returns the function the host calls each tick to run due timers.
local vi = ...
local timers = {}

function vi.every(ms, fn)
    if type(ms) ~= "number" or ms < 0 then
        error("vi.every(ms, fn) needs a number of milliseconds", 2)
    end
    if type(fn) ~= "function" then
        error("vi.every(ms, fn) needs a function", 2)
    end
    if #timers >= 64 then
        error("a mod can have 64 timers", 2)
    end
    local timer = { ms = ms, fn = fn }
    timers[#timers + 1] = timer
    return timer
end

function vi.cancel(timer)
    if type(timer) == "table" then
        timer.cancelled = true
    end
end

local keys = {
    BACKSPACE = 0x08, TAB = 0x09, ENTER = 0x0D, SHIFT = 0x10, CTRL = 0x11, ALT = 0x12,
    ESCAPE = 0x1B, SPACE = 0x20, PAGE_UP = 0x21, PAGE_DOWN = 0x22, END = 0x23, HOME = 0x24,
    LEFT = 0x25, UP = 0x26, RIGHT = 0x27, DOWN = 0x28, INSERT = 0x2D, DELETE = 0x2E,
}
for i = 0, 9 do
    keys[tostring(i)] = 0x30 + i
    keys["NUMPAD" .. i] = 0x60 + i
end
for i = 0, 25 do
    keys[string.char(65 + i)] = 0x41 + i
end
for i = 1, 12 do
    keys["F" .. i] = 0x6F + i
end
vi.keys = keys

return function(now)
    local i = 1
    while i <= #timers do
        local timer = timers[i]
        if timer.cancelled then
            table.remove(timers, i)
        else
            if not timer.last then
                timer.last = now
            elseif (now - timer.last) % 4294967296 >= timer.ms then
                timer.last = now
                timer.fn(vi)
            end
            i = i + 1
        end
    end
end
