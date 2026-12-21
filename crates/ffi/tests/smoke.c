/* Links the built library through the committed header, as a native app does. */
#include <stdio.h>
#include <string.h>

#include "viewer.h"

#define CHECK(condition)                                            \
  do {                                                              \
    if (!(condition)) {                                             \
      fprintf(stderr, "%s:%d: check failed: %s\n", __FILE__, __LINE__, #condition); \
      return 1;                                                     \
    }                                                               \
  } while (0)

int main(void) {
  CHECK(viewer_abi_version() == VIEWER_ABI_VERSION);
  CHECK(viewer_version() != NULL && strlen(viewer_version()) > 0);

  CHECK(viewer_core_new(NULL) == VIEWER_STATUS_NULL_POINTER);
  CHECK(viewer_last_error() != NULL);

  ViewerCore *core = NULL;
  CHECK(viewer_core_new(&core) == VIEWER_STATUS_OK);
  CHECK(core != NULL);
  CHECK(viewer_last_error() == NULL);

  uint64_t millis = 0;
  CHECK(viewer_core_next_reconnect_delay_ms(core, &millis) == VIEWER_STATUS_OK);
  CHECK(millis > 0);

  viewer_core_free(core);
  viewer_core_free(NULL);

  printf("viewer-ffi %s, ABI %u\n", viewer_version(), viewer_abi_version());
  return 0;
}
