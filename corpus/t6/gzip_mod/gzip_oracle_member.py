# tier: 6
# features: gzip, zlib
# expect: stdout
import gzip
member = bytes.fromhex("1f8b08000000000002ffcb48cdc9c95728cf2fca49010085114a0d0b000000")
print(gzip.decompress(member))
flagged = bytes.fromhex("1f8b08080000000002ff612e74787400cb48cdc9c95728cf2fca49010085114a0d0b000000")
print(gzip.decompress(flagged))
bad_crc = member[:-8] + b"\x00\x00\x00\x00" + member[-4:]
try:
    gzip.decompress(bad_crc)
except gzip.BadGzipFile as error:
    print("BadGzipFile:", error)
