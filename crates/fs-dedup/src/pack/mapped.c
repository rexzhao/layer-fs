// Keep SEH within the C copy so an in-page fault cannot unwind through Rust.
#define WIN32_LEAN_AND_MEAN
#include <windows.h>
#include <string.h>

const unsigned char *dedupfs_view_open(HANDLE file, size_t size) {
    HANDLE mapping = CreateFileMappingW(file, NULL, PAGE_READONLY, 0, 0, NULL);
    if (!mapping) return NULL;
    const unsigned char *base = MapViewOfFile(mapping, FILE_MAP_READ, 0, 0, size);
    DWORD error = GetLastError();
    CloseHandle(mapping);
    if (!base) SetLastError(error);
    return base;
}

int dedupfs_view_copy(const unsigned char *base, size_t offset, unsigned char *out, size_t size) {
    __try {
        memcpy(out, base + offset, size);
        return 1;
    } __except (GetExceptionCode() == EXCEPTION_IN_PAGE_ERROR
                    ? EXCEPTION_EXECUTE_HANDLER : EXCEPTION_CONTINUE_SEARCH) {
        return 0;
    }
}

void dedupfs_view_close(const unsigned char *base) {
    UnmapViewOfFile(base);
}
