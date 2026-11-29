#import <AppKit/AppKit.h>

typedef void (*ArchivePickerCompletion)(void *, const char *const *, size_t, int);

#ifdef ARCHIVE_TEST_FIXTURES
static __weak NSSavePanel *archive_test_panel;

int archive_picker_visible(void) {
    return archive_test_panel.isVisible;
}

void archive_picker_cancel(void) {
    [archive_test_panel cancel:nil];
}
#endif

void archive_choose_paths(int mode, void *context, ArchivePickerCompletion complete) {
    NSSavePanel *panel;
    if (mode == 2) {
        panel = [NSSavePanel savePanel];
        panel.canCreateDirectories = YES;
    } else {
        NSOpenPanel *open = [NSOpenPanel openPanel];
        open.canChooseFiles = mode == 0 || mode == 3;
        open.canChooseDirectories = mode == 1 || mode == 3 || mode == 4;
        open.allowsMultipleSelection = mode == 3 || mode == 4;
        open.canCreateDirectories = mode == 1;
        panel = open;
    }
#ifdef ARCHIVE_TEST_FIXTURES
    archive_test_panel = panel;
#endif
    [panel beginWithCompletionHandler:^(NSModalResponse response) {
        if (response != NSModalResponseOK) {
            complete(context, NULL, 0, 0);
            return;
        }
        if (mode == 2) {
            const char *path = panel.URL.fileSystemRepresentation;
            complete(context, &path, 1, path == NULL);
            return;
        }
        NSArray<NSURL *> *urls = ((NSOpenPanel *)panel).URLs;
        size_t count = urls.count;
        if (count == 0) {
            complete(context, NULL, 0, 1);
            return;
        }
        const char **paths = calloc(count, sizeof(*paths));
        if (paths == NULL) {
            complete(context, NULL, 0, 1);
            return;
        }
        int invalid = 0;
        for (size_t index = 0; index < count; index++) {
            paths[index] = urls[index].fileSystemRepresentation;
            if (paths[index] == NULL) {
                invalid = 1;
                break;
            }
        }
        complete(context, paths, count, invalid);
        free(paths);
    }];
}
