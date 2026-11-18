import hashlib
import json

N = 5000


def main():
    ring = [[-65.613617 + i * 0.0061, 43.420273 - i * 0.0037] for i in range(14)]
    feature = {
        "type": "Feature",
        "properties": {"name": "Canada"},
        "geometry": {"type": "Polygon", "coordinates": [ring]},
    }
    text = json.dumps({"type": "FeatureCollection", "features": [feature]}, indent=4)
    # Write coordinates with 17 significant digits, as GeoJSON exporters do.
    for point in ring:
        for x in point:
            text = text.replace(repr(x), "%.17g" % x)
    docs = [json.loads(text) for _ in range(N)]
    data = json.dumps(docs, separators=(",", ":"))
    print(len(text), len(data), hashlib.md5(data.encode("utf-8")).hexdigest())


main()
