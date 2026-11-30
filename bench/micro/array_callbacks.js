// find, map and filter with small callbacks over short arrays (three to eight entries), the
// shape of most array callbacks in application code.
const N = 400000;

function main() {
    const lists = [];
    for (let size = 3; size <= 8; size++) {
        const list = [];
        for (let i = 0; i < size; i++) {
            list.push({ id: `entry-${size}-${i}`, weight: i * 3 + size, enabled: (i + size) % 3 !== 0 });
        }
        lists.push(list);
    }
    let found = 0;
    let total = 0;
    for (let i = 0; i < N; i++) {
        const list = lists[i % lists.length];
        const target = list[i % list.length].id;
        const hit = list.find(entry => entry.id === target);
        if (hit) found += hit.weight;
        total += list.map(entry => entry.weight * 2).length;
        total += list.filter(entry => entry.enabled).length;
    }
    console.log(found, total);
}

main();
