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

/* A secret store the size of this test: it keeps one secret. */
typedef struct {
  char key[64];
  char secret[64];
  int has_secret;
  int destroyed;
} Keychain;

static int keychain_get(void *user_data, const char *key, ViewerSecretReply *reply) {
  Keychain *keychain = user_data;
  if (!keychain->has_secret || strcmp(keychain->key, key) != 0) {
    return VIEWER_SECRET_NOT_FOUND;
  }
  return viewer_secret_reply_value(reply, keychain->secret) == VIEWER_STATUS_OK
             ? VIEWER_SECRET_OK
             : VIEWER_SECRET_FAILED;
}

static int keychain_set(void *user_data, const char *key, const char *secret,
                        ViewerSecretReply *reply) {
  Keychain *keychain = user_data;
  (void)reply;
  if (strlen(key) >= sizeof keychain->key || strlen(secret) >= sizeof keychain->secret) {
    return VIEWER_SECRET_FAILED;
  }
  strcpy(keychain->key, key);
  strcpy(keychain->secret, secret);
  keychain->has_secret = 1;
  return VIEWER_SECRET_OK;
}

static int keychain_delete(void *user_data, const char *key, ViewerSecretReply *reply) {
  Keychain *keychain = user_data;
  (void)reply;
  if (keychain->has_secret && strcmp(keychain->key, key) == 0) {
    keychain->has_secret = 0;
  }
  return VIEWER_SECRET_OK;
}

static void keychain_destroy(void *user_data) {
  ((Keychain *)user_data)->destroyed = 1;
}

/* Adds, lists, edits and removes a camera, with the password in `keychain`. */
static int library_round_trip(const char *directory, Keychain *keychain) {
  ViewerSecretStore secrets = {keychain, keychain_get, keychain_set, keychain_delete,
                               keychain_destroy};
  ViewerLibrary *library = NULL;
  CHECK(viewer_library_open(directory, &secrets, &library) == VIEWER_STATUS_OK);

  ViewerProfile profile = {"main", "Main", 1280, 720, "H264", NULL};
  ViewerCamera camera = {0, "Door", "192.0.2.10", "admin", "hunter2", "", "", "main",
                         &profile, 1, 0, 0};
  uint64_t id = 0;
  CHECK(viewer_library_add(library, &camera, &id) == VIEWER_STATUS_OK);
  CHECK(id == 1);
  CHECK(keychain->has_secret && strcmp(keychain->secret, "hunter2") == 0);

  ViewerCameraList *list = NULL;
  CHECK(viewer_library_list(library, &list) == VIEWER_STATUS_OK);
  CHECK(viewer_camera_list_len(list) == 1);
  const ViewerCamera *listed = viewer_camera_list_get(list, 0);
  CHECK(listed != NULL && listed->id == id);
  CHECK(strcmp(listed->name, "Door") == 0 && strcmp(listed->password, "hunter2") == 0);
  CHECK(listed->profile_count == 1 && listed->profiles[0].width == 1280);
  CHECK(viewer_camera_list_get(list, 1) == NULL);
  viewer_camera_list_free(list);

  camera.id = id;
  camera.name = "Front door";
  CHECK(viewer_library_update(library, &camera) == VIEWER_STATUS_OK);
  CHECK(viewer_library_remove(library, id) == VIEWER_STATUS_OK);
  CHECK(!keychain->has_secret);

  CHECK(!keychain->destroyed);
  viewer_library_free(library);
  CHECK(keychain->destroyed);
  return 0;
}

/* With a directory argument, also exercises the camera library in it. */
int main(int argc, char **argv) {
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

  if (argc > 1) {
    Keychain keychain;
    memset(&keychain, 0, sizeof keychain);
    if (library_round_trip(argv[1], &keychain) != 0) {
      return 1;
    }
  }

  /* The stream types and callbacks compile in C, and a bad URL is refused. */
  ViewerStreamConfig config = {.url = "http://camera.invalid/stream"};
  ViewerStreamCallbacks callbacks = {0};
  ViewerStream *stream = (ViewerStream *)&callbacks;
  CHECK(viewer_stream_start(&config, &callbacks, &stream) == VIEWER_STATUS_INVALID_ARGUMENT);
  CHECK(stream == NULL);
  CHECK(viewer_stream_stop(NULL) == VIEWER_STATUS_NULL_POINTER);
  viewer_stream_free(NULL);

  printf("viewer-ffi %s, ABI %u\n", viewer_version(), viewer_abi_version());
  return 0;
}
