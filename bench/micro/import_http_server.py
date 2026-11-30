# Cold import: The imports of PLB's http-server program.
# A cold-start row (corpus/tools/micro.py): each run is a fresh process.
import random, json, concurrent.futures, urllib.request, http.server, threading, io

print(http.server.HTTPStatus.OK.phrase, json.dumps([io.SEEK_END]), concurrent.futures.FIRST_COMPLETED)
