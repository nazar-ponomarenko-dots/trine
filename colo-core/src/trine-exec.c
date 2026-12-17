/* trine-critical command execution: isolated process group, idle and hard
 * timeouts, tree kill, captured output and spill-to-artifact.
 *
 * Ported from trine's tools/exec.rs. The observable contract is unchanged:
 * environments that disable interactivity, line-oriented output with empty
 * lines dropped, a final newline, and a 12 KiB / 150 line spill threshold. */
#include "trine_exec.h"

#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#define SPILL_THRESHOLD_BYTES (12 * 1024)
#define SPILL_FIRST_LINES 30
#define SPILL_LAST_LINES 80
#define KILL_GRACE_MS 1000
#define READ_CHUNK 8192

extern char **environ;

typedef struct {
    char **lines;
    size_t len;
    size_t cap;
} LineList;

static void lines_free(LineList *list) {
    for (size_t i = 0; i < list->len; i++) {
        free(list->lines[i]);
    }
    free(list->lines);
    list->lines = NULL;
    list->len = 0;
    list->cap = 0;
}

static int lines_push(LineList *list, char *line) {
    if (list->len == list->cap) {
        size_t grown = list->cap ? list->cap * 2 : 32;
        char **next = realloc(list->lines, grown * sizeof(char *));
        if (!next) {
            return -1;
        }
        list->lines = next;
        list->cap = grown;
    }
    list->lines[list->len++] = line;
    return 0;
}

static char *lines_join(const LineList *list) {
    size_t total = 1;
    for (size_t i = 0; i < list->len; i++) {
        total += strlen(list->lines[i]) + 1;
    }
    char *out = malloc(total);
    if (!out) {
        return NULL;
    }
    size_t offset = 0;
    for (size_t i = 0; i < list->len; i++) {
        size_t len = strlen(list->lines[i]);
        memcpy(out + offset, list->lines[i], len);
        offset += len;
        out[offset++] = '\n';
    }
    out[offset] = '\0';
    while (offset >= 2 && out[offset - 1] == '\n' && out[offset - 2] == '\n') {
        out[--offset] = '\0';
    }
    return out;
}

size_t trine_strip_ansi(char *text, size_t len) {
    size_t read_at = 0;
    size_t write_at = 0;
    while (read_at < len) {
        unsigned char byte = (unsigned char)text[read_at];
        if (byte == 0x1b && read_at + 1 < len && text[read_at + 1] == '[') {
            size_t j = read_at + 2;
            /* CSI: parameter bytes 0x30-0x3F, intermediates 0x20-0x2F,
               then exactly one final byte 0x40-0x7E. */
            while (j < len && (unsigned char)text[j] >= 0x30 && (unsigned char)text[j] <= 0x3f) {
                j++;
            }
            while (j < len && (unsigned char)text[j] >= 0x20 && (unsigned char)text[j] <= 0x2f) {
                j++;
            }
            if (j < len && (unsigned char)text[j] >= 0x40 && (unsigned char)text[j] <= 0x7e) {
                j++;
            }
            read_at = j;
        } else {
            text[write_at++] = text[read_at++];
        }
    }
    text[write_at] = '\0';
    return write_at;
}

typedef struct {
    char *pending;
    size_t pending_len;
    size_t pending_cap;
    LineList lines;
} StreamReader;

static void stream_free(StreamReader *reader) {
    free(reader->pending);
    lines_free(&reader->lines);
    memset(reader, 0, sizeof(*reader));
}

static int stream_push(StreamReader *reader, const char *data, size_t len) {
    if (reader->pending_len + len + 1 > reader->pending_cap) {
        size_t grown = reader->pending_cap ? reader->pending_cap : 8192;
        while (grown < reader->pending_len + len + 1) {
            grown *= 2;
        }
        char *next = realloc(reader->pending, grown);
        if (!next) {
            return -1;
        }
        reader->pending = next;
        reader->pending_cap = grown;
    }
    memcpy(reader->pending + reader->pending_len, data, len);
    reader->pending_len += len;
    return 0;
}

static int stream_take_line(StreamReader *reader, const char *line, size_t len) {
    char *copy = malloc(len + 1);
    if (!copy) {
        return -1;
    }
    memcpy(copy, line, len);
    copy[len] = '\0';
    size_t stripped = trine_strip_ansi(copy, len);
    while (stripped > 0 && (copy[stripped - 1] == '\r' || copy[stripped - 1] == '\n')) {
        copy[--stripped] = '\0';
    }
    if (stripped == 0) {
        free(copy);
        return 0;
    }
    if (lines_push(&reader->lines, copy) < 0) {
        free(copy);
        return -1;
    }
    return 0;
}

static int stream_consume(StreamReader *reader) {
    size_t consumed = 0;
    while (consumed < reader->pending_len) {
        char *newline = memchr(reader->pending + consumed, '\n', reader->pending_len - consumed);
        if (!newline) {
            break;
        }
        size_t len = (size_t)(newline - (reader->pending + consumed)) + 1;
        if (stream_take_line(reader, reader->pending + consumed, len) < 0) {
            return -1;
        }
        consumed += len;
    }
    if (consumed) {
        memmove(reader->pending, reader->pending + consumed, reader->pending_len - consumed);
        reader->pending_len -= consumed;
    }
    return 0;
}

static int stream_finish(StreamReader *reader) {
    if (reader->pending_len) {
        int rc = stream_take_line(reader, reader->pending, reader->pending_len);
        reader->pending_len = 0;
        return rc;
    }
    return 0;
}

static unsigned long long now_ms(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (unsigned long long)ts.tv_sec * 1000ull + (unsigned long long)(ts.tv_nsec / 1000000);
}

static int group_is_empty(pid_t pgid) {
    if (kill(-pgid, 0) == -1) {
        return 1;
    }
    DIR *proc = opendir("/proc");
    if (!proc) {
        return 0;
    }
    struct dirent *entry;
    int empty = 1;
    while ((entry = readdir(proc))) {
        char *end = NULL;
        long pid = strtol(entry->d_name, &end, 10);
        if (!end || *end || pid <= 0) {
            continue;
        }
        char path[64];
        snprintf(path, sizeof(path), "/proc/%ld/stat", pid);
        FILE *file = fopen(path, "r");
        if (!file) {
            continue;
        }
        char buffer[4096];
        size_t n = fread(buffer, 1, sizeof(buffer) - 1, file);
        fclose(file);
        buffer[n] = '\0';
        char *close = strrchr(buffer, ')');
        if (!close) {
            continue;
        }
        char state = 0;
        long parent = 0;
        long group = 0;
        if (sscanf(close + 1, " %c %ld %ld", &state, &parent, &group) < 3) {
            continue;
        }
        if (group == (long)pgid && state != 'Z') {
            empty = 0;
            break;
        }
    }
    closedir(proc);
    return empty;
}

void trine_exec_default_options(TrineExecOptions *options) {
    if (!options) {
        return;
    }
    options->idle_timeout_ms = 60000;
    options->hard_timeout_ms = 180000;
    options->artifact_dir = ".trine/artifacts";
}

static int mkdir_parents(const char *path) {
    char *copy = strdup(path);
    if (!copy) {
        return -ENOMEM;
    }
    size_t len = strlen(copy);
    for (size_t i = 1; i <= len; i++) {
        if (copy[i] != '/' && copy[i] != '\0') {
            continue;
        }
        char saved = copy[i];
        copy[i] = '\0';
        if (mkdir(copy, 0755) < 0 && errno != EEXIST) {
            int error = errno;
            free(copy);
            return -error;
        }
        copy[i] = saved;
    }
    free(copy);
    return 0;
}

static int write_artifact(const char *dir, pid_t pgid, const char *content, size_t len,
                          char **path_out) {
    if (!dir || !path_out) {
        return 0;
    }
    *path_out = NULL;
    int rc = mkdir_parents(dir);
    if (rc != 0) {
        return rc;
    }
    size_t size = strlen(dir) + 64;
    char *path = malloc(size);
    if (!path) {
        return -ENOMEM;
    }
    snprintf(path, size, "%s/cmd_%ld.log", dir, (long)pgid);
    FILE *file = fopen(path, "w");
    if (!file) {
        int error = errno;
        free(path);
        return -error;
    }
    size_t written = fwrite(content, 1, len, file);
    int closed = fclose(file);
    if (written != len || closed != 0) {
        remove(path);
        free(path);
        return -EIO;
    }
    *path_out = path;
    return 0;
}

void trine_exec_output_free(TrineExecOutput *out) {
    if (!out) {
        return;
    }
    free(out->command);
    free(out->stdout_text);
    free(out->stderr_text);
    free(out->artifact_path);
    memset(out, 0, sizeof(*out));
}

/* Join stdout and stderr into the full log and guarantee a final newline. */
static char *compose_full_log(const char *stdout_text, const char *stderr_text, size_t *len_out) {
    size_t stdout_len = strlen(stdout_text);
    size_t stderr_len = strlen(stderr_text);
    size_t capacity = stdout_len + (stderr_len ? stderr_len + 10 : 0) + 2;
    char *full = malloc(capacity);
    if (!full) {
        return NULL;
    }
    size_t offset = 0;
    memcpy(full + offset, stdout_text, stdout_len);
    offset += stdout_len;
    if (stderr_len) {
        memcpy(full + offset, "\n[stderr]\n", 10);
        offset += 10;
        memcpy(full + offset, stderr_text, stderr_len);
        offset += stderr_len;
    }
    if (offset == 0 || full[offset - 1] != '\n') {
        full[offset++] = '\n';
    }
    full[offset] = '\0';
    if (len_out) {
        *len_out = offset;
    }
    return full;
}

/* Above the spill threshold, save the full log and keep only the head/tail of
 * each stream. Returns 0 (including when spilling is skipped) or -ENOMEM. */
static int spill_if_needed(const TrineExecOptions *options, pid_t pid, const char *full,
                           size_t offset, char **stdout_io, char **stderr_io,
                           char **artifact_out) {
    if (artifact_out) {
        *artifact_out = NULL;
    }
    size_t line_count = 0;
    for (size_t i = 0; i < offset; i++) {
        line_count += full[i] == '\n';
    }
    if (offset <= SPILL_THRESHOLD_BYTES && line_count <= 150) {
        return 0;
    }
    char *artifact = NULL;
    if (write_artifact(options->artifact_dir, pid, full, offset, &artifact) != 0 || !artifact) {
        return 0;
    }
    LineList all = {0};
    char *copy = strdup(full);
    if (!copy) {
        free(artifact);
        return -ENOMEM;
    }
    char *cursor = copy;
    while (cursor && *cursor) {
        char *newline = strchr(cursor, '\n');
        if (newline) {
            *newline = '\0';
        }
        lines_push(&all, strdup(cursor));
        cursor = newline ? newline + 1 : NULL;
    }
    free(copy);
    LineList head = {0};
    LineList tail = {0};
    for (size_t i = 0; i < all.len && i < SPILL_FIRST_LINES; i++) {
        lines_push(&head, strdup(all.lines[i]));
    }
    size_t tail_start = all.len > SPILL_LAST_LINES ? all.len - SPILL_LAST_LINES : 0;
    for (size_t i = tail_start; i < all.len; i++) {
        lines_push(&tail, strdup(all.lines[i]));
    }
    char *head_text = lines_join(&head);
    char *tail_text = lines_join(&tail);
    lines_free(&all);
    lines_free(&head);
    lines_free(&tail);
    if (!head_text || !tail_text) {
        free(head_text);
        free(tail_text);
        free(artifact);
        return -ENOMEM;
    }
    free(*stdout_io);
    free(*stderr_io);
    *stdout_io = head_text;
    *stderr_io = tail_text;
    if (artifact_out) {
        *artifact_out = artifact;
    } else {
        free(artifact);
    }
    return 0;
}

static int spawn_process(const char *command, int out_pipe[2], int err_pipe[2],
                          pid_t *pid_out) {
    if (pipe(out_pipe) < 0) {
        return -errno;
    }
    if (pipe(err_pipe) < 0) {
        int error = errno;
        close(out_pipe[0]);
        close(out_pipe[1]);
        return -error;
    }
    pid_t pid = fork();
    if (pid < 0) {
        int error = errno;
        close(out_pipe[0]);
        close(out_pipe[1]);
        close(err_pipe[0]);
        close(err_pipe[1]);
        return -error;
    }
    if (pid == 0) {
        setsid();
        int devnull = open("/dev/null", O_RDONLY);
        if (devnull >= 0) {
            dup2(devnull, STDIN_FILENO);
            close(devnull);
        }
        dup2(out_pipe[1], STDOUT_FILENO);
        dup2(err_pipe[1], STDERR_FILENO);
        close(out_pipe[0]);
        close(out_pipe[1]);
        close(err_pipe[0]);
        close(err_pipe[1]);
        setenv("CI", "true", 1);
        setenv("TERM", "dumb", 1);
        setenv("NO_COLOR", "1", 1);
        setenv("PAGER", "cat", 1);
        setenv("GIT_PAGER", "cat", 1);
        setenv("GIT_TERMINAL_PROMPT", "0", 1);
        setenv("DEBIAN_FRONTEND", "noninteractive", 1);
        setenv("PIP_DISABLE_PIP_VERSION_CHECK", "1", 1);
        const char *bash = access("/bin/bash", X_OK) == 0 ? "/bin/bash" : "bash";
        execl(bash, bash, "-c", command, (char *)NULL);
        _exit(127);
    }
    close(out_pipe[1]);
    close(err_pipe[1]);
    fcntl(out_pipe[0], F_SETFL, fcntl(out_pipe[0], F_GETFL) | O_NONBLOCK);
    fcntl(err_pipe[0], F_SETFL, fcntl(err_pipe[0], F_GETFL) | O_NONBLOCK);
    *pid_out = pid;
    return 0;
}

/* Read both pipes until EOF, a reaped child, or a timeout. */
static void pump_streams(pid_t pid, int *out_fd, int *err_fd, StreamReader *out_reader,
                         StreamReader *err_reader, const TrineExecOptions *options,
                         unsigned long long hard_deadline, int *finished, int *timed_out,
                         int *status) {
    char chunk[READ_CHUNK];
    while (*out_fd >= 0 || *err_fd >= 0) {
        int reaped = waitpid(pid, status, WNOHANG);
        if (reaped == pid) {
            *finished = 1;
            break;
        }
        unsigned long long now = now_ms();
        if (now >= hard_deadline) {
            *timed_out = 1;
            break;
        }
        unsigned long long remaining = hard_deadline - now;
        unsigned long long wait =
            remaining < options->idle_timeout_ms ? remaining : options->idle_timeout_ms;
        struct pollfd fds[2];
        int count = 0;
        int out_index = -1;
        if (*out_fd >= 0) {
            out_index = count;
            fds[count].fd = *out_fd;
            fds[count].events = POLLIN;
            fds[count].revents = 0;
            count++;
        }
        if (*err_fd >= 0) {
            fds[count].fd = *err_fd;
            fds[count].events = POLLIN;
            fds[count].revents = 0;
            count++;
        }
        int ready = poll(fds, (nfds_t)count, (int)wait);
        if (ready < 0) {
            if (errno == EINTR) {
                continue;
            }
            break;
        }
        if (ready == 0) {
            *timed_out = 1;
            break;
        }
        for (int index = 0; index < count; index++) {
            if (!fds[index].revents) {
                continue;
            }
            int fd = fds[index].fd;
            ssize_t n = read(fd, chunk, sizeof(chunk));
            if (n > 0) {
                StreamReader *reader = index == out_index ? out_reader : err_reader;
                if (stream_push(reader, chunk, (size_t)n) < 0 || stream_consume(reader) < 0) {
                    return;
                }
            } else if (n == 0 || (n < 0 && errno != EAGAIN && errno != EINTR)) {
                if (index == out_index) {
                    close(*out_fd);
                    *out_fd = -1;
                } else {
                    close(*err_fd);
                    *err_fd = -1;
                }
            }
        }
    }
}

/* SIGTERM the group, then SIGKILL it after a short grace if it survives. */
static void terminate_process(pid_t pid, int finished, int *status) {
    kill(-pid, SIGTERM);
    if (finished) {
        return;
    }
    unsigned long long grace_end = now_ms() + KILL_GRACE_MS;
    while (now_ms() < grace_end && !group_is_empty(pid)) {
        struct timespec pause = {0, 20 * 1000 * 1000};
        nanosleep(&pause, NULL);
    }
    if (!group_is_empty(pid)) {
        kill(-pid, SIGKILL);
    }
    if (waitpid(pid, status, 0) < 0 && errno != ECHILD) {
        /* keep status as-is */
    }
}

/* Consume whatever is still buffered after the child is gone. */
static void drain_pipe(int *fd, StreamReader *reader) {
    char chunk[READ_CHUNK];
    while (*fd >= 0) {
        ssize_t n = read(*fd, chunk, sizeof(chunk));
        if (n > 0) {
            if (stream_push(reader, chunk, (size_t)n) < 0 || stream_consume(reader) < 0) {
                break;
            }
            continue;
        }
        if (n < 0 && errno == EINTR) {
            continue;
        }
        break;
    }
    if (*fd >= 0) {
        close(*fd);
        *fd = -1;
    }
}

int trine_exec_run(const char *command, const TrineExecOptions *options, TrineExecOutput *out) {
    if (!command || !out) {
        return -EINVAL;
    }
    TrineExecOptions defaults;
    if (!options) {
        trine_exec_default_options(&defaults);
        options = &defaults;
    }
    memset(out, 0, sizeof(*out));
    unsigned long long started = now_ms();

    int out_pipe[2];
    int err_pipe[2];
    pid_t pid = 0;
    int spawn_rc = spawn_process(command, out_pipe, err_pipe, &pid);
    if (spawn_rc != 0) {
        return spawn_rc;
    }

    StreamReader out_reader = {0};
    StreamReader err_reader = {0};
    int out_fd = out_pipe[0];
    int err_fd = err_pipe[0];
    int finished = 0;
    int timed_out = 0;
    int status = 0;
    unsigned long long hard_deadline = started + options->hard_timeout_ms;

    pump_streams(pid, &out_fd, &err_fd, &out_reader, &err_reader, options, hard_deadline,
                 &finished, &timed_out, &status);
    terminate_process(pid, finished, &status);
    drain_pipe(&out_fd, &out_reader);
    drain_pipe(&err_fd, &err_reader);
    stream_finish(&out_reader);
    stream_finish(&err_reader);
    int drain = 0;
    while (waitpid(-pid, &drain, WNOHANG) > 0) {
    }

    char *stdout_text = lines_join(&out_reader.lines);
    char *stderr_text = lines_join(&err_reader.lines);
    stream_free(&out_reader);
    stream_free(&err_reader);

    out->command = strdup(command);
    out->timed_out = timed_out;
    out->duration_ms = now_ms() - started;
    if (WIFEXITED(status)) {
        out->exit_code = WEXITSTATUS(status);
        out->has_exit_code = 1;
    }
    if (!stdout_text) {
        stdout_text = strdup("");
    }
    if (!stderr_text) {
        stderr_text = strdup("");
    }
    if (!out->command || !stdout_text || !stderr_text) {
        free(stdout_text);
        free(stderr_text);
        trine_exec_output_free(out);
        return -ENOMEM;
    }

    size_t full_len = 0;
    char *full = compose_full_log(stdout_text, stderr_text, &full_len);
    if (!full) {
        free(stdout_text);
        free(stderr_text);
        trine_exec_output_free(out);
        return -ENOMEM;
    }
    char *artifact = NULL;
    int spill_rc = spill_if_needed(options, pid, full, full_len, &stdout_text, &stderr_text,
                                   &artifact);
    free(full);
    if (spill_rc != 0) {
        free(stdout_text);
        free(stderr_text);
        trine_exec_output_free(out);
        return spill_rc;
    }
    out->artifact_path = artifact;
    out->stdout_text = stdout_text;
    out->stderr_text = stderr_text;
    return 0;
}
