const N = 5000;

function main() {
    const ring = [];
    for (let i = 0; i < 14; i++) {
        ring.push([-65.613617 + i * 0.0061, 43.420273 - i * 0.0037]);
    }
    const feature = {
        type: "Feature",
        properties: { name: "Canada" },
        geometry: { type: "Polygon", coordinates: [ring] },
    };
    let text = JSON.stringify({ type: "FeatureCollection", features: [feature] }, null, 4);
    // Write coordinates with 17 significant digits, as GeoJSON exporters do.
    for (const point of ring) {
        for (const x of point) {
            text = text.replaceAll(String(x), x.toPrecision(17));
        }
    }
    const docs = [];
    for (let i = 0; i < N; i++) {
        docs.push(JSON.parse(text));
    }
    const data = JSON.stringify(docs);
    console.log(text.length, data.length);
}

main();
