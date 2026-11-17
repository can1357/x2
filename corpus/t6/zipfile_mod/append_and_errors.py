# tier: 6
# features: zipfile
# expect: stdout
import io, zipfile
buffer = io.BytesIO()
with zipfile.ZipFile(buffer, "w", zipfile.ZIP_DEFLATED) as archive:
    archive.writestr("a.txt", "text as str")
with zipfile.ZipFile(buffer, "a") as archive:
    archive.writestr("b.txt", b"appended")
with zipfile.ZipFile(buffer) as archive:
    print(archive.namelist(), archive.read("a.txt"), archive.getinfo("b.txt").file_size)
    try:
        archive.read("missing")
    except KeyError as error:
        print("KeyError:", error)
    try:
        archive.writestr("c", b"")
    except ValueError as error:
        print("ValueError:", error)
print(zipfile.is_zipfile(io.BytesIO(buffer.getvalue())), zipfile.is_zipfile(io.BytesIO(b"PK")))
