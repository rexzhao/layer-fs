// Console lifetime for the stock WinFsp NT passthrough and memory callbacks.
// Closing the parent's stdin pipe stops this dispatcher only.
#include <stdio.h>
#include "ptfs.h"
#include "memfs.h"

static NTSTATUS run_memory(PWSTR drive, PWSTR prefix)
{
    MEMFS *fs = NULL;
    NTSTATUS status = MemfsCreateFunnel(MemfsNet | MemfsCaseInsensitive | MemfsNoSlowio,
        5000, 4096, 64 * 1024 * 1024, 0, 0, 0, L"P8MEMFS", prefix, NULL, &fs);
    if (!NT_SUCCESS(status))
        return status;
    status = FspFileSystemSetMountPoint(MemfsFileSystem(fs), drive);
    if (NT_SUCCESS(status))
        status = MemfsStart(fs);
    if (NT_SUCCESS(status))
    {
        (void)getchar();
        MemfsStop(fs);
    }
    MemfsDelete(fs);
    return status;
}

static NTSTATUS run_passthrough(PWSTR source, PWSTR drive, PWSTR prefix)
{
    PTFS *fs = NULL;
    NTSTATUS status = PtfsCreate(source, 5000, 0, prefix, drive, 0, &fs);
    if (NT_SUCCESS(status))
    {
        status = FspFileSystemStartDispatcher(fs->FileSystem, 0);
        if (NT_SUCCESS(status))
        {
            (void)getchar();
            FspFileSystemStopDispatcher(fs->FileSystem);
        }
        PtfsDelete(fs);
    }
    return status;
}

int wmain(int argc, wchar_t **argv)
{
    if (argc != 4)
        return 2;
    NTSTATUS status = *argv[1] ? run_passthrough(argv[1], argv[2], argv[3])
                               : run_memory(argv[2], argv[3]);
    if (!NT_SUCCESS(status))
        fprintf(stderr, "benchmark mount failed: 0x%08lx\n", (ULONG)status);
    return NT_SUCCESS(status) ? 0 : 1;
}
