import ctypes
import json
import struct
from safetensors import _safetensors_rust as st
data = struct.pack("<4f", 1.0, 2.0, 3.0, 4.0)
buf = ctypes.create_string_buffer(data, len(data))
spec = st.TensorSpec(dtype="float32", shape=[2, 2], data_ptr=ctypes.addressof(buf), data_len=len(data))
print(spec.dtype, spec.shape)
blob = st.serialize({"w": spec}, metadata={"k": "v"})
print(type(blob).__name__, len(blob))
out = st.deserialize(blob)
for name, info in out:
    print(name, info["dtype"], info["shape"], struct.unpack("<4f", bytes(info["data"])))
size = struct.unpack("<Q", blob[:8])[0]
header = json.loads(blob[8 : 8 + size])
print(sorted(header), header["__metadata__"], header["w"])
import tempfile, os
with tempfile.TemporaryDirectory() as d:
    fn = os.path.join(d, "t.safetensors")
    st.serialize_file({"w": spec}, fn, metadata={"k": "v"})
    with open(fn, "rb") as f:
        print(f.read() == blob)
try:
    st.deserialize(b"\x00" * 4)
except st.SafetensorError as e:
    print("SafetensorError", e)
