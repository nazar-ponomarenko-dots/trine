#ifndef COLO_CORE_TRINE_EXEC_H
#define COLO_CORE_TRINE_EXEC_H
#include <stddef.h>

/* Run one shell command in its own session/process group with idle and hard
 * timeouts, captured output and spill-to-artifact. Blocking; callers on an
 * async runtime should run it on a blocking thread. */
typedef struct {
    unsigned idle_timeout_ms;
    unsigned hard_timeout_ms;
    /* Directory for spilled logs; NULL disables spilling. */
    const char *artifact_dir;
} TrineExecOptions;

typedef struct {
    char *command;
    int exit_code;
    int has_exit_code;
    int timed_out;
    unsigned long long duration_ms;
    char *stdout_text;
    char *stderr_text;
    char *artifact_path; /* NULL when nothing was spilled */
} TrineExecOutput;

void trine_exec_default_options(TrineExecOptions *options);
/* Returns 0 or a negative errno (spawn/pipe failures). */
int trine_exec_run(const char *command, const TrineExecOptions *options, TrineExecOutput *out);
void trine_exec_output_free(TrineExecOutput *out);
/* Strip ANSI CSI sequences in place; returns the new length. */
size_t trine_strip_ansi(char *text, size_t len);

#endif
