// The launch of one mesh draw by the card (`launch.rs`): an amplification
// shader of ours in front of every translated mesh shader. It reads the
// title's record where the title's passes wrote it, bounds it as the clamp
// of `indirect.rs` bounds a mesh record, charges the list's budget the same
// way, and launches the mesh groups. Nothing runs between the draws: no
// pass of ours, no wait for every earlier shader write.
//
// Compiled with the Windows SDK's dxc (signed by its dxil.dll) and kept as
// bytes in `launch_code.rs`, which says how; a test in `pipeline::host`
// runs those bytes on the card and checks they do what this source says.

// The payload every translated mesh shader declares and never reads
// (`victory_shader::emit::MESH_PAYLOAD_BYTES`, 4 bytes).
struct Payload {
    uint unused;
};
groupshared Payload payload;

// `direct`: the group count of a mesh dispatch the CPU knows (the title's
// DispatchMesh), or bit 31 plus the record's offset from its aligned SRV.
cbuffer Launch : register(b0, space9) {
    uint direct;
    uint takeRest;
};
// The record: three words, x, y, z (the console's mesh dispatches are
// one-dimensional).
ByteAddressBuffer record : register(t0, space9);
// The list's work so far in its first word; the largest group count a
// record asked for and the groups asked in all in the next two (read back
// when the list has run, as the clamp leaves them).
RWByteAddressBuffer budget : register(u0, space9);

static const uint BUDGET = 1u << 27;
static const uint RECORD_FLAG = 1u << 31;

[numthreads(1, 1, 1)]
void main() {
    uint3 g = uint3(0, 0, 0);
    if ((direct & RECORD_FLAG) == 0) {
        // Known on the CPU, as before: no budget, the host's limit only.
        g = uint3(min(direct, 65535u), 1u, 1u);
    } else {
        uint3 asked = record.Load3(direct & 15u);
        // Unwritten mesh records contain all ones. The local indirect clamp
        // rejects them without charging the list or reading garbage meshlets.
        if (asked.x > 65535u) asked = 0;
        g = uint3(min(asked.x, 65535u), min(asked.y, 1u), min(asked.z, 1u));
        uint cost = g.x * g.y * g.z * 128u;
        // As the clamp charges one record: a record that does not fit whole
        // runs empty and takes the rest of the budget.
        bool fit = true;
        if (cost > 0) {
            uint before;
            budget.InterlockedOr(0, 0, before);
            fit = false;
            [allow_uav_condition]
            while (before < BUDGET) {
                bool fits = BUDGET - before >= cost;
                if (!fits && !takeRest) break;
                uint next = fits ? before + cost : BUDGET;
                uint prev;
                budget.InterlockedCompareExchange(0, before, next, prev);
                if (prev == before) {
                    fit = BUDGET - before >= cost;
                    break;
                }
                before = prev;
            }
        }
        if (!fit) {
            g = uint3(0, 0, 0);
        }
        uint was;
        if (!fit) budget.InterlockedAdd(12, 1, was);
        if (cost >= (1u << 22)) budget.InterlockedMax(16, cost, was);
        budget.InterlockedMax(4, asked.x, was);
        budget.InterlockedAdd(8, min(asked.x, 1u << 24), was);
    }
    payload.unused = 0;
    DispatchMesh(g.x, g.y, g.z, payload);
}
