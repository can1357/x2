import os

N = 100

def main():
    failed = 0
    for i in range(N):
        pid = os.fork()
        if pid == 0:
            os._exit(0)
        _, status = os.waitpid(pid, 0)
        if status != 0:
            failed += 1
    print(N, failed)

main()
