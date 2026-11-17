# tier: 6
# features: zipfile, zlib
# expect: stdout
import io, zipfile
buffer = io.BytesIO()
with zipfile.ZipFile(buffer, "w") as archive:
    archive.writestr("stored.txt", b"plain " * 10)
    archive.writestr(zipfile.ZipInfo("deflated.txt", (2020, 1, 2, 3, 4, 6)), b"deflate me " * 200,
                     compress_type=zipfile.ZIP_DEFLATED)
    archive.writestr("dir/nested.bin", bytes(range(256)), compress_type=zipfile.ZIP_DEFLATED, compresslevel=9)
with zipfile.ZipFile(io.BytesIO(buffer.getvalue())) as archive:
    for info in archive.infolist():
        print(info.filename, info.file_size, info.compress_type, info.date_time if info.filename == "deflated.txt" else "")
    print(archive.read("deflated.txt")[:22], archive.read("dir/nested.bin")[-2:])
    print(archive.testzip(), archive.namelist())
    with archive.open("stored.txt") as f:
        print(f.read(6), f.read())
try:
    zipfile.ZipFile(io.BytesIO(b"not a zip"))
except zipfile.BadZipFile as error:
    print("BadZipFile:", error)
