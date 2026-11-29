let calls = 0, original;
function select(items, wanted) {
    return items.filter((item, i, src) => {
        if (src !== items || i !== 0) throw new Error("callback args");
        calls++;
        if (wanted === 77) { delete src[0]; return true; }
        if (wanted === 88) throw 88;
        return item.id === wanted;
    });
}
const rows = [{id: 2}];
for (let i=0; i<160; i++) if (select(rows, i & 2).length !== ((i & 2) ? 1 : 0)) throw Error("out");
try { select(rows, 88); throw Error("expected throw"); } catch(e) { if(e!==88) throw e; }
original = rows[0];
if (select(rows, 77)[0] !== original || calls !== 162 || 0 in rows) throw Error("callback replay");
let getters=0;
Object.defineProperty(rows, 0, {get(){getters++;return original;}});
if(select(rows, 2)[0] !== original || getters!==1 || calls!==163) throw Error("accessor");
console.log("single ok");
