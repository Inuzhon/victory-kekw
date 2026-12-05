local open = true
local page = 1
local selected = { 1, 1, 1 }
local titles = { "Inspector", "Entity", "Session" }

local function entity_rows(vi)
    local entity = vi.entity
    if not entity or (vi.does_entity_exist and not vi.does_entity_exist(entity)) then
        return { "Entity unavailable", "Back" }
    end

    local rows = {
        vi.get_entity_model and string.format("Model   0x%X", vi.get_entity_model(entity))
            or "Model unavailable",
        vi.get_entity_heading and string.format("Heading   %.1f", vi.get_entity_heading(entity))
            or "Heading unavailable",
    }
    if vi.get_entity_coords then
        local position = vi.get_entity_coords(entity)
        rows[#rows + 1] =
            string.format("Position   %.2f / %.2f / %.2f", position.x, position.y, position.z)
        if vi.get_screen_coord_from_world_coord then
            local sx, sy = vi.get_screen_coord_from_world_coord(position)
            rows[#rows + 1] = sx and string.format("Screen point   %.3f / %.3f", sx, sy)
                or "Screen point unavailable"
        end
    end
    rows[#rows + 1] = "Back"
    return rows
end

local function get_rows(vi)
    if page == 2 then
        return entity_rows(vi)
    end
    if page == 3 then
        return {
            vi.get_game_timer and string.format("Game timer   %u", vi.get_game_timer())
                or "Game timer unavailable",
            vi.character and vi.get_perschar_outfit
                and string.format("Outfit   %u", vi.get_perschar_outfit(vi.character))
                or "Outfit unavailable",
            "Back",
        }
    end
    return { "Entity  >", "Session  >" }
end

return function(vi)
    local input = vi.menu_input
    if input == "toggle" then
        open = not open
    end
    if not open then
        return
    end

    local rows = get_rows(vi)
    local index = math.min(selected[page], #rows)
    if input == "up" then
        index = (index - 2) % #rows + 1
    elseif input == "down" then
        index = index % #rows + 1
    end
    selected[page] = index

    if input == "back" or (input == "select" and rows[index] == "Back") then
        if page == 1 then
            open = false
            return
        end
        page = 1
        rows = get_rows(vi)
    elseif input == "select" and page == 1 then
        page = index + 1
        selected[page] = 1
        rows = get_rows(vi)
    end

    vi.show_menu(titles[page], selected[page], rows)
end
