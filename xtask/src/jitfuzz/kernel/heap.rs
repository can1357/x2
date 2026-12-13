//! Mutable containers, shared storage and object identity across loop iterations.

use super::{Family, Input, MASK};

/// Each model keeps only the observable contents and alias relationships of its guest heap.
pub(super) const FAMILIES: &[Family] = &[
    Family {
        name: "splice",
        py: (
            "m_line = [0] * 7",
            r"m_src = x % 6
m_dst = (y ^ salt) % 7
m_line[m_src] = y
m_line[m_dst:m_dst + 1] = m_line[m_src:m_src + 2]
m_out = m_line.pop((z & 7) - 8)
v = (m_out + m_line[m_dst]) & 2147483647",
        ),
        ts: (
            "const m_line: number[] = [0, 0, 0, 0, 0, 0, 0];",
            r"const m_src = x % 6;
const m_dst = (y ^ salt) % 7;
m_line[m_src] = y;
m_line.splice(m_dst, 1, ...m_line.slice(m_src, m_src + 2));
const m_out = m_line.splice((z & 7) - 8, 1)[0];
v = (m_out + m_line[m_dst]) & 2147483647;",
        ),
        eval: |Input { x, y, z, salt, .. }, line| {
            let src = (x % 6) as usize;
            let dst = ((y ^ salt) % 7) as usize;
            // Snapshot the source before moving the tail, even when the ranges overlap.
            line[src] = y;
            let next = line[src + 1];
            line.copy_within(dst + 1..7, dst + 2);
            line[dst] = y;
            line[dst + 1] = next;
            let pop = (z & 7) as usize;
            let removed = line[pop];
            line.copy_within(pop + 1.., pop);
            (removed + line[dst]) & MASK
        },
    },
    Family {
        name: "map-order",
        py: (
            "m_book = {}",
            r"m_probe = 1 + ((x ^ salt) & 7)
m_write = 1 + (y & 7)
if i >= pivot:
    m_book.pop(m_probe, None)
m_book[m_write] = z & 255
if i < pivot:
    v = (m_book[m_write] << 9) | m_book.get(m_probe, 256)
else:
    v = 0
    for m_key, m_val in m_book.items():
        v = ((v * 17) ^ (m_key << 8) ^ m_val) & 2147483647",
        ),
        ts: (
            "const m_book = new Map<number, number>();",
            r"const m_probe = 1 + ((x ^ salt) & 7);
const m_write = 1 + (y & 7);
if (i >= pivot) m_book.delete(m_probe);
m_book.set(m_write, z & 255);
if (i < pivot) {
  v = (m_book.get(m_write)! << 9) | (m_book.get(m_probe) ?? 256);
} else {
  v = 0;
  for (const [m_key, m_val] of m_book) {
    v = ((v * 17) ^ (m_key << 8) ^ m_val) & 2147483647;
  }
}",
        ),
        eval: |Input {
                   x,
                   y,
                   z,
                   i,
                   pivot,
                   salt,
               },
               entries| {
            // Packed key/value pairs in insertion order. Key zero marks the unused suffix.
            let probe = 1 + ((x ^ salt) & 7);
            if i >= pivot
                && let Some(pos) = entries.iter().position(|pair| pair >> 8 == probe)
            {
                entries.copy_within(pos + 1.., pos);
                entries[7] = 0;
            }
            let key = 1 + (y & 7);
            let pos = entries
                .iter()
                .position(|&pair| pair == 0 || pair >> 8 == key)
                .unwrap();
            entries[pos] = (key << 8) | (z & 255);
            if i < pivot {
                let read = entries.iter().find(|&&pair| pair >> 8 == probe);
                return ((z & 255) << 9) | read.map_or(256, |pair| pair & 255);
            }
            entries
                .iter()
                .take_while(|&&pair| pair != 0)
                .fold(0_u32, |v, &pair| (v.wrapping_mul(17) ^ pair) & MASK)
        },
    },
    Family {
        name: "byte-views",
        py: (
            r"m_bytes = bytearray(8)
m_signed = memoryview(m_bytes)[1:].cast('b')",
            r"m_idx = (x ^ salt) % 7
m_write = m_idx if i < pivot else m_idx + 1
m_signed[m_idx] = (z & 255) - 128
m_bytes[m_write] = (m_bytes[m_write] + y) & 255
v = ((m_signed[m_idx] + 128) << 16) | (m_bytes[m_write] << 8) | m_bytes[z & 7]",
        ),
        ts: (
            r"const m_bytes = new Uint8Array(8);
const m_signed = new Int8Array(m_bytes.buffer, 1);",
            r"const m_idx = (x ^ salt) % 7;
const m_write = i < pivot ? m_idx : m_idx + 1;
m_signed[m_idx] = (z & 255) - 128;
m_bytes[m_write] += y;
v = ((m_signed[m_idx] + 128) << 16) | (m_bytes[m_write] << 8) | m_bytes[z & 7];",
        ),
        eval: |Input {
                   x,
                   y,
                   z,
                   i,
                   pivot,
                   salt,
               },
               bytes| {
            let index = ((x ^ salt) % 7) as usize;
            let write = index + usize::from(i >= pivot);
            // Adding 128 to a signed byte flips the sign bit of its unsigned representation.
            bytes[index + 1] = (z & 255) ^ 128;
            bytes[write] = (bytes[write] + y) & 255;
            ((bytes[index + 1] ^ 128) << 16) | (bytes[write] << 8) | bytes[(z & 7) as usize]
        },
    },
    Family {
        name: "shadow-field",
        py: (
            r"class M_Node:
    pass
M_Node.value = salt
m_node = M_Node()",
            r"m_prev = m_node.value
m_node.value = x
if i == pivot or (i > pivot and z & salt):
    del m_node.value
    M_Node.value = y
v = (m_prev + m_node.value) & 2147483647",
        ),
        ts: (
            r"const m_proto = { value: salt };
const m_node: { value?: number } = Object.create(m_proto);",
            r"const m_prev = m_node.value!;
m_node.value = x;
if (i === pivot || (i > pivot && (z & salt))) {
  delete m_node.value;
  m_proto.value = y;
}
v = (m_prev + m_node.value!) & 2147483647;",
        ),
        eval: |Input {
                   x,
                   y,
                   z,
                   i,
                   pivot,
                   salt,
               },
               state| {
            let prev = if i == 0 { salt } else { state[0] };
            state[0] = if i == pivot || (i > pivot && z & salt != 0) {
                y
            } else {
                x
            };
            (prev + state[0]) & MASK
        },
    },
    Family {
        name: "retain",
        py: (
            r"m_cells = [[0], [0], [0], [0]]
m_saved = m_cells[0]",
            r"m_cells[(x ^ salt) & 3] = [x]
m_saved[0] ^= y
m_live = m_cells[z & 3]
v = (m_live[0] + m_saved[0]) & 2147483647
if m_saved is m_live:
    v ^= salt
if z & 4:
    m_saved = m_live",
        ),
        ts: (
            r"const m_cells: number[][] = [[0], [0], [0], [0]];
let m_saved = m_cells[0];",
            r"m_cells[(x ^ salt) & 3] = [x];
m_saved[0] ^= y;
const m_live = m_cells[z & 3];
v = (m_live[0] + m_saved[0]) & 2147483647;
if (m_saved === m_live) v ^= salt;
if (z & 4) m_saved = m_live;",
        ),
        eval: |Input { x, y, z, salt, .. }, cells| {
            // Slot 4 identifies the retained cell. Slot 5 holds it if its owner replaced it.
            let replace = (x ^ salt) & 3;
            if cells[4] == replace {
                cells[5] = cells[replace as usize];
                cells[4] = 5;
            }
            cells[replace as usize] = x;
            let saved = cells[4] as usize;
            cells[saved] ^= y;
            let live = z & 3;
            let sum = (cells[live as usize] + cells[saved]) & MASK;
            if z & 4 != 0 {
                cells[4] = live;
            }
            if saved == live as usize {
                sum ^ salt
            } else {
                sum
            }
        },
    },
    Family {
        name: "holes",
        py: (
            r"m_gap = object()
m_sparse = [m_gap] * 8",
            r"if i >= pivot:
    m_sparse[(x ^ salt) & 7] = m_gap
m_sparse[y & 7] = None if z & 256 else z & 255
m_sum = 0
for m_index, m_item in enumerate(m_sparse):
    if m_item is not m_gap:
        m_sum += (m_index + 1) * (257 if m_item is None else m_item + 1)
v = m_sum",
        ),
        ts: (
            "const m_sparse = new Array<number | undefined>(8);",
            r"if (i >= pivot) delete m_sparse[(x ^ salt) & 7];
m_sparse[y & 7] = (z & 256) ? undefined : z & 255;
let m_sum = 0;
m_sparse.forEach((item: number | undefined, index: number) => {
  m_sum += (index + 1) * ((item ?? 256) + 1);
});
v = m_sum;",
        ),
        eval: |Input {
                   x,
                   y,
                   z,
                   i,
                   pivot,
                   salt,
               },
               scores| {
            // forEach skips holes (0), but visits explicit undefined (257) and zero (1).
            if i >= pivot {
                scores[((x ^ salt) & 7) as usize] = 0;
            }
            scores[(y & 7) as usize] = if z & 256 == 0 { (z & 255) + 1 } else { 257 };
            (1..)
                .zip(scores.iter())
                .map(|(weight, score)| weight * score)
                .sum()
        },
    },
    Family {
        // The exit that publishes the fresh ring must restore both edges of the cycle.
        name: "cycle-escape",
        py: (
            r"class M_Link:
    def __init__(self, m_value):
        self.value = m_value
        self.next = self
m_held = M_Link(0)",
            r"m_left = M_Link(x)
m_right = M_Link(y ^ m_held.value)
m_left.next = m_right
m_right.next = m_left
if i == pivot or (i > pivot and z & 1):
    m_held = m_left
m_left.next.next.value ^= z
m_held.next.value = (m_held.next.value + salt) & 2147483647
v = (m_left.value ^ (m_right.value << 1) ^ (m_held.value << 2) ^ (m_held.next.value << 3)) & 2147483647",
        ),
        ts: (
            r"class M_Link {
  value: number;
  next: M_Link;
  constructor(m_value: number) {
    this.value = m_value;
    this.next = this;
  }
}
let m_held = new M_Link(0);",
            r"const m_left = new M_Link(x);
const m_right = new M_Link(y ^ m_held.value);
m_left.next = m_right;
m_right.next = m_left;
if (i === pivot || (i > pivot && (z & 1))) m_held = m_left;
m_left.next.next.value ^= z;
m_held.next.value = (m_held.next.value + salt) & 2147483647;
v = (m_left.value ^ (m_right.value << 1) ^ (m_held.value << 2) ^ (m_held.next.value << 3)) & 2147483647;",
        ),
        eval: |Input {
                   x,
                   y,
                   z,
                   i,
                   pivot,
                   salt,
               },
               ring| {
            let left = x ^ z;
            let right = y ^ ring[0];
            let publish = i == pivot || (i > pivot && z & 1 != 0);
            if publish {
                ring[0] = left;
                ring[1] = right;
            }
            // The original root points to itself; every published root has a distinct successor.
            let next = usize::from(i >= pivot);
            ring[next] = (ring[next] + salt) & MASK;
            let right = if publish { ring[1] } else { right };
            (left ^ (right << 1) ^ (ring[0] << 2) ^ (ring[next] << 3)) & MASK
        },
    },
    Family {
        // All keys have identical fields at lookup, even during replacement.
        name: "identity-keys",
        py: (
            r"class M_Key: pass
m_keys = [M_Key(), M_Key()]
m_table = {m_keys[0]: 0, m_keys[1]: 0}",
            r"m_slot = i & 1
m_old = m_keys[m_slot]
m_peer = m_keys[1 - m_slot]
m_old.tag = x
m_peer.tag = x
m_table[m_peer] ^= y
if i == pivot or (i > pivot and z & salt):
    m_new = M_Key()
    m_new.tag = m_old.tag
    m_table[m_new] = m_table[m_old] ^ z
    del m_table[m_old]
    m_keys[m_slot] = m_new
m_live = m_keys[m_slot]
m_table[m_live] = (m_table[m_live] + m_peer.tag) & 2147483647
v = (m_table.get(m_old, salt) ^ (m_table[m_live] << 1) ^ (m_table[m_peer] << 2)) & 2147483647",
        ),
        ts: (
            r"const m_keys = [{ tag: 0 }, { tag: 0 }];
const m_table = new Map<{ tag: number }, number>();
m_table.set(m_keys[0], 0);
m_table.set(m_keys[1], 0);",
            r"const m_slot = i & 1;
const m_old = m_keys[m_slot];
const m_peer = m_keys[1 - m_slot];
m_old.tag = x;
m_peer.tag = x;
m_table.set(m_peer, m_table.get(m_peer)! ^ y);
if (i === pivot || (i > pivot && (z & salt))) {
  const m_new = { tag: m_old.tag };
  m_table.set(m_new, m_table.get(m_old)! ^ z);
  m_table.delete(m_old);
  m_keys[m_slot] = m_new;
}
const m_live = m_keys[m_slot];
m_table.set(m_live, (m_table.get(m_live)! + m_peer.tag) & 2147483647);
v = ((m_table.get(m_old) ?? salt) ^ (m_table.get(m_live)! << 1) ^ (m_table.get(m_peer)! << 2)) & 2147483647;",
        ),
        eval: |Input {
                   x,
                   y,
                   z,
                   i,
                   pivot,
                   salt,
               },
               entries| {
            let slot = (i & 1) as usize;
            let peer = 1 - slot;
            entries[peer] ^= y;
            let replace = i == pivot || (i > pivot && z & salt != 0);
            if replace {
                entries[slot] ^= z;
            }
            entries[slot] = (entries[slot] + x) & MASK;
            let old = if replace { salt } else { entries[slot] };
            (old ^ (entries[slot] << 1) ^ (entries[peer] << 2)) & MASK
        },
    },
    Family {
        name: "element-kinds",
        py: (
            r"m_dense = [0, 0, 0, 0]
m_box = [0]",
            r"m_src = (x ^ salt) & 3
m_dst = m_src ^ (1 + (y & 1))
m_dense[m_src] = (x & 255) + (0.5 if i >= pivot and (i ^ pivot) & 1 == 0 else 0)
m_saved = m_dense[m_dst]
if i >= pivot:
    m_dense[m_dst] = m_box
m_box[0] ^= (z >> 2) & 511
m_seen = m_dense[z & 3]
v = 512 + m_saved[0] if m_saved is m_box else int(m_saved * 2)
v |= (512 + m_seen[0] if m_seen is m_box else int(m_seen * 2)) << 10
if m_saved in m_dense:
    v |= 1048576",
        ),
        ts: (
            r"const m_dense: (number | { value: number })[] = [0, 0, 0, 0];
const m_box = { value: 0 };",
            r"const m_src = (x ^ salt) & 3;
const m_dst = m_src ^ (1 + (y & 1));
m_dense[m_src] = (x & 255) + (i >= pivot && ((i ^ pivot) & 1) === 0 ? 0.5 : 0);
const m_saved = m_dense[m_dst];
if (i >= pivot) m_dense[m_dst] = m_box;
m_box.value ^= (z >> 2) & 511;
const m_seen = m_dense[z & 3];
v = typeof m_saved === 'number' ? m_saved * 2 : 512 + m_saved.value;
v |= (typeof m_seen === 'number' ? m_seen * 2 : 512 + m_seen.value) << 10;
if (m_dense.includes(m_saved)) v |= 1048576;",
        ),
        eval: |Input {
                   x,
                   y,
                   z,
                   i,
                   pivot,
                   salt,
               },
               slots| {
            // Numbers are in half units; 512 denotes the shared box, not its contents.
            let src = ((x ^ salt) & 3) as usize;
            let dst = src ^ (1 + (y & 1) as usize);
            slots[src] = 2 * (x & 255) + u32::from(i >= pivot && (i ^ pivot) & 1 == 0);
            let saved = slots[dst];
            if i >= pivot {
                slots[dst] = 512;
            }
            slots[4] ^= (z >> 2) & 511;
            let read = |slot| if slot == 512 { 512 + slots[4] } else { slot };
            read(saved)
                | (read(slots[(z & 3) as usize]) << 10)
                | (u32::from(slots[..4].contains(&saved)) << 20)
        },
    },
    Family {
        // After the first overlapping move, alternate forward and backward copies.
        name: "view-move",
        py: (
            r"m_words = memoryview(bytearray(16)).cast('H')
m_src = m_words[:4]
m_dst = m_words[4:]",
            r"if i == pivot:
    m_dst = m_words[1:5]
m_lane = (x ^ salt) & 3
m_pick = z & 3
m_src[m_lane] = (m_src[m_lane] + y) & 65535
m_dst[:] = m_src
m_dst[m_pick] ^= (z >> 2) & 65535
v = (m_src[m_lane] << 15) ^ (m_dst[m_pick] << 7) ^ m_dst[m_lane]
if i >= pivot:
    m_src, m_dst = m_dst, m_src",
        ),
        ts: (
            r"const m_words = new Uint16Array(8);
let m_src = m_words.subarray(0, 4);
let m_dst = m_words.subarray(4);",
            r"if (i === pivot) m_dst = m_words.subarray(1, 5);
const m_lane = (x ^ salt) & 3;
const m_pick = z & 3;
m_src[m_lane] += y;
m_dst.set(m_src);
m_dst[m_pick] ^= (z >> 2) & 65535;
v = (m_src[m_lane] << 15) ^ (m_dst[m_pick] << 7) ^ m_dst[m_lane];
if (i >= pivot) {
  const m_tmp = m_src;
  m_src = m_dst;
  m_dst = m_tmp;
}",
        ),
        eval: |Input {
                   x,
                   y,
                   z,
                   i,
                   pivot,
                   salt,
               },
               words| {
            let src = usize::from(i > pivot && (i ^ pivot) & 1 != 0);
            let dst = if i < pivot { 4 } else { 1 - src };
            let lane = ((x ^ salt) & 3) as usize;
            let pick = (z & 3) as usize;
            words[src + lane] = (words[src + lane] + y) & 65535;
            words.copy_within(src..src + 4, dst);
            words[dst + pick] ^= (z >> 2) & 65535;
            (words[src + lane] << 15) ^ (words[dst + pick] << 7) ^ words[dst + lane]
        },
    },
    Family {
        // A saved constant-key load can refer to the retired box after a computed deletion.
        name: "shape-detach",
        py: (
            "m_row = {'left': [0], 'right': [0]}",
            r"m_key = 'right' if (x ^ salt) & 1 else 'left'
m_saved = m_row['left']
m_cell = m_row[m_key]
m_cell[0] ^= y
if i == pivot or (i > pivot and z & 2):
    del m_row[m_key]
    m_row['retired'] = m_cell
    m_row[m_key] = [m_cell[0] ^ z]
m_saved[0] = (m_saved[0] + salt) & 2147483647
v = (m_row['left'][0] ^ (m_row['right'][0] << 1) ^ (m_row.get('retired', m_saved)[0] << 2)) & 2147483647",
        ),
        ts: (
            "const m_row: Record<string, number[]> = { left: [0], right: [0] };",
            r"const m_key = (x ^ salt) & 1 ? 'right' : 'left';
const m_saved = m_row.left;
const m_cell = m_row[m_key];
m_cell[0] ^= y;
if (i === pivot || (i > pivot && (z & 2))) {
  delete m_row[m_key];
  m_row.retired = m_cell;
  m_row[m_key] = [m_cell[0] ^ z];
}
m_saved[0] = (m_saved[0] + salt) & 2147483647;
v = (m_row.left[0] ^ (m_row.right[0] << 1) ^ ((m_row.retired ?? m_saved)[0] << 2)) & 2147483647;",
        ),
        eval: |Input {
                   x,
                   y,
                   z,
                   i,
                   pivot,
                   salt,
               },
               row| {
            let slot = ((x ^ salt) & 1) as usize;
            row[slot] ^= y;
            let replace = i == pivot || (i > pivot && z & 2 != 0);
            if replace {
                row[2] = row[slot];
                row[slot] ^= z;
            }
            let saved = if replace && slot == 0 { 2 } else { 0 };
            row[saved] = (row[saved] + salt) & MASK;
            let retired = if i < pivot { row[0] } else { row[2] };
            (row[0] ^ (row[1] << 1) ^ (retired << 2)) & MASK
        },
    },
];
