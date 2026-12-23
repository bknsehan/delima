/*
 * DELIMA Library privilege-separated native package transaction service.
 *
 * The unprivileged Library UI calls Prepare/Commit/Cancel on the system bus.
 * Every Prepare asks polkitd for io.delima.library.transaction with user
 * interaction, so the DELIMA polkit agent shows the prompt. The prepared
 * transaction stays locked in this process until Commit verifies the reviewed
 * digest, or until Cancel or the review timeout releases it.
 */
#define _GNU_SOURCE
#include "tx.h"

#include <polkit/polkit.h>
#include <systemd/sd-bus.h>
#include <systemd/sd-event.h>

#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <stdarg.h>
#include <time.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

#define BUS_NAME "io.delima.Library"
#define OBJECT_PATH "/io/delima/Library"
#define INTERFACE "io.delima.Library.Transaction"
#define ACTION "io.delima.library.transaction"
#define MAX_PACKAGES 256

static PolkitAuthority *g_authority;
static sd_event *g_event;
static sd_event_source *g_review_timer;
static char g_token[33];
static char g_owner[128];
static int g_session;
static unsigned g_review_seconds = 300;
static volatile sig_atomic_t g_stop;
static int g_in_call;

static void log_msg(const char *fmt, ...)
{
	va_list ap;
	va_start(ap, fmt);
	fprintf(stderr, "delima-library-txd: ");
	vfprintf(stderr, fmt, ap);
	fprintf(stderr, "\n");
	va_end(ap);
	fflush(stderr);
}

static int valid_package(const char *name)
{
	size_t len = strlen(name);
	if (len == 0 || len > 255 || name[0] == '-')
		return 0;
	for (const char *p = name; *p; p++) {
		if ((*p >= 'a' && *p <= 'z') || (*p >= 'A' && *p <= 'Z') ||
		    (*p >= '0' && *p <= '9') || *p == '@' || *p == '.' || *p == '_' ||
		    *p == '+' || *p == '-')
			continue;
		return 0;
	}
	return 1;
}

static void new_token(void)
{
	unsigned char raw[16];
	int fd = open("/dev/urandom", O_RDONLY | O_CLOEXEC);
	if (fd < 0 || read(fd, raw, sizeof raw) != (ssize_t)sizeof raw)
		snprintf(g_token, sizeof g_token, "%ld", (long)getpid() ^ (long)time(NULL));
	else
		for (int i = 0; i < 16; i++)
			sprintf(g_token + i * 2, "%02x", raw[i]);
	g_token[32] = 0;
	if (fd >= 0)
		close(fd);
}

static int authorize(sd_bus_message *m, const char *mode, char *const *packages, int count)
{
	if (!g_authority) {
		log_msg("polkit authority unavailable; refusing");
		return 0;
	}
	sd_bus_creds *creds = NULL;
	pid_t pid = 0;
	uid_t uid = 0;
	if (sd_bus_query_sender_creds(m, SD_BUS_CREDS_PID | SD_BUS_CREDS_EUID, &creds) < 0 ||
	    sd_bus_creds_get_pid(creds, &pid) < 0 ||
	    sd_bus_creds_get_euid(creds, &uid) < 0) {
		if (creds)
			sd_bus_creds_unref(creds);
		log_msg("cannot read caller credentials; refusing");
		return 0;
	}
	sd_bus_creds_unref(creds);
	char list[600];
	size_t used = 0;
	list[0] = 0;
	for (int i = 0; i < count && used < sizeof list - 2; i++)
		used += (size_t)snprintf(list + used, sizeof list - used, "%s%s",
					 i ? " " : "", packages[i]);

	PolkitDetails *details = polkit_details_new();
	if (!details) {
		log_msg("cannot allocate polkit details; refusing");
		return 0;
	}
	polkit_details_insert(details, "io.delima.library.mode", mode);
	polkit_details_insert(details, "io.delima.library.packages", list);
	PolkitSubject *subject = polkit_unix_process_new_for_owner((gint)pid, 0, (gint)uid);
	GError *error = NULL;
	PolkitAuthorizationResult *result = subject ? polkit_authority_check_authorization_sync(
		g_authority, subject, ACTION, details,
		POLKIT_CHECK_AUTHORIZATION_FLAGS_ALLOW_USER_INTERACTION, NULL, &error) : NULL;
	int authorized = result && polkit_authorization_result_get_is_authorized(result);
	if (!authorized)
		log_msg("authorization for pid %u uid %u %s refused%s%s", pid, uid, mode,
			error ? ": " : "", error ? error->message : "");
	if (result)
		g_object_unref(result);
	if (error)
		g_error_free(error);
	if (subject)
		g_object_unref(subject);
	g_object_unref(details);
	return authorized;
}

static void review_timeout_disable(void)
{
	if (g_review_timer) {
		sd_event_source_set_enabled(g_review_timer, SD_EVENT_OFF);
		sd_event_source_unref(g_review_timer);
		g_review_timer = NULL;
	}
}

static int on_review_timeout(sd_event_source *source, uint64_t usec, void *userdata)
{
	(void)usec;
	(void)userdata;
	log_msg("review window expired after %u s; releasing the prepared transaction",
		g_review_seconds);
	sd_event_source_set_enabled(source, SD_EVENT_OFF);
	g_review_timer = NULL;
	sd_event_source_unref(source);
	tx_session_close();
	g_owner[0] = 0;
	g_session = 0;
	return 0;
}

static int arm_review_timeout(void)
{
	uint64_t now = 0;
	if (sd_event_now(g_event, CLOCK_MONOTONIC, &now) < 0)
		return -1;
	return sd_event_add_time(g_event, &g_review_timer, CLOCK_MONOTONIC,
				 now + (uint64_t)g_review_seconds * 1000000ULL, 0,
				 on_review_timeout, NULL);
}

static int reply_status(sd_bus_message *m, const char *status, const char *a, const char *b,
			const char *c, const char *d)
{
	return sd_bus_reply_method_return(m, "(sssss)", status, a ? a : "", b ? b : "",
					  c ? c : "", d ? d : "");
}

static int reply_result(sd_bus_message *m, const char *status, const char *message)
{
	return sd_bus_reply_method_return(m, "(ss)", status, message ? message : "");
}

static int method_prepare(sd_bus_message *m, void *userdata, sd_bus_error *error)
{
	(void)userdata;
	(void)error;
	g_in_call = 1;
	int reply;
	const char *mode = NULL;
	int r = sd_bus_message_read(m, "s", &mode);
	if (r < 0) {
		reply = r;
		goto out;
	}
	char *names[MAX_PACKAGES];
	int count = 0;
	r = sd_bus_message_enter_container(m, 'a', "s");
	if (r < 0) {
		reply = r;
		goto out;
	}
	const char *name = NULL;
	while ((r = sd_bus_message_read(m, "s", &name)) > 0) {
		if (!valid_package(name)) {
			reply = reply_status(m, "error", "Invalid package name.", NULL, NULL, NULL);
			goto out;
		}
		if (count >= MAX_PACKAGES) {
			reply = reply_status(m, "error", "Too many selected packages.", NULL, NULL,
					     NULL);
			goto out;
		}
		names[count++] = (char *)name;
	}
	sd_bus_message_exit_container(m);
	if (strcmp(mode, "upgrade") && strcmp(mode, "install") && strcmp(mode, "remove")) {
		reply = reply_status(m, "error", "Unsupported transaction mode.", NULL, NULL, NULL);
		goto out;
	}
	if (strcmp(mode, "upgrade") && count == 0) {
		reply = reply_status(m, "error", "No packages were selected.", NULL, NULL, NULL);
		goto out;
	}
	if (!strcmp(mode, "remove") && count != 1) {
		reply = reply_status(m, "error", "Review one removal at a time.", NULL, NULL, NULL);
		goto out;
	}
	if (!strcmp(mode, "upgrade") && count != 0) {
		reply = reply_status(m, "error", "A system upgrade takes no package list.", NULL,
				     NULL, NULL);
		goto out;
	}
	if (g_session) {
		reply = reply_status(m, "busy",
				     "Another native transaction is waiting for review.", NULL,
				     NULL, NULL);
		goto out;
	}
	if (!authorize(m, mode, names, count)) {
		reply = reply_status(m, "denied",
				     "Authorization was cancelled or denied. No package data was changed.",
				     NULL, NULL, NULL);
		goto out;
	}
	char err[4096] = "";
	int rc = tx_session_open(mode, (const char *const *)names, count, err, sizeof err);
	if (rc == TX_EMPTY) {
		tx_session_close();
		reply = reply_status(m, "empty", "No pending changes.", NULL, NULL, NULL);
		goto out;
	}
	if (rc != TX_OK) {
		tx_session_close();
		reply = reply_status(m, "error", err, NULL, NULL, NULL);
		goto out;
	}
	new_token();
	const char *sender = sd_bus_message_get_sender(m);
	snprintf(g_owner, sizeof g_owner, "%s", sender ? sender : "");
	g_session = 1;
	if (arm_review_timeout() < 0)
		log_msg("cannot arm the review timeout; the transaction stays locked until commit");
	reply = sd_bus_reply_method_return(m, "(sssss)", "ok", g_token, tx_digest(),
					   tx_state(), tx_plan_text());
out:
	g_in_call = 0;
	return reply;
}

static int method_commit(sd_bus_message *m, void *userdata, sd_bus_error *error)
{
	(void)userdata;
	(void)error;
	g_in_call = 1;
	int reply;
	const char *token = NULL;
	int r = sd_bus_message_read(m, "s", &token);
	if (r < 0) {
		g_in_call = 0;
		return r;
	}
	const char *sender = sd_bus_message_get_sender(m);
	if (!g_session || !token || strcmp(token, g_token) ||
	    (g_owner[0] && (!sender || strcmp(sender, g_owner)))) {
		g_in_call = 0;
		return reply_result(m, "expired",
				    "The reviewed transaction is no longer prepared. Review again.");
	}
	review_timeout_disable();
	char err[4096] = "";
	int rc = tx_commit_session(err, sizeof err);
	tx_session_close();
	g_owner[0] = 0;
	g_session = 0;
	switch (rc) {
	case TX_OK:
		reply = reply_result(m, "ok", "System packages were updated.");
		break;
	case TX_CHANGED:
		reply = reply_result(m, "changed",
				     "The transaction changed after review. Nothing was applied.");
		break;
	case TX_INTERRUPTED:
		reply = reply_result(m, "interrupted", err);
		break;
	default:
		reply = reply_result(m, "error", err);
		break;
	}
	g_in_call = 0;
	return reply;
}

static int method_cancel(sd_bus_message *m, void *userdata, sd_bus_error *error)
{
	(void)userdata;
	(void)error;
	const char *token = NULL;
	int r = sd_bus_message_read(m, "s", &token);
	if (r < 0)
		return r;
	const char *sender = sd_bus_message_get_sender(m);
	int released = g_session && token && !strcmp(token, g_token) &&
		       (!g_owner[0] || (sender && !strcmp(sender, g_owner)));
	if (released) {
		review_timeout_disable();
		tx_session_close();
		g_owner[0] = 0;
		g_session = 0;
	}
	return sd_bus_reply_method_return(m, "b", released);
}

static void on_stop_signal(int sig)
{
	(void)sig;
	g_stop = 1;
}

/* Stops the daemon outside an in-flight method call. During Commit the
 * transaction handler interrupts libalpm instead, so the reply stays on the
 * bus. */
static int on_stop_poll(sd_event_source *source, uint64_t usec, void *userdata)
{
	(void)usec;
	(void)userdata;
	if (g_stop && !g_in_call) {
		log_msg("stopping; releasing a prepared transaction if any");
		review_timeout_disable();
		tx_session_close();
		g_owner[0] = 0;
		g_session = 0;
		sd_event_exit(g_event, 0);
		return 0;
	}
	return sd_event_source_set_time(source, usec + 200000) < 0 ? 0 : 0;
}

int main(int argc, char **argv)
{
	if (argc == 2 && !strcmp(argv[1], "--check-config"))
		return tx_check_config();
	signal(SIGPIPE, SIG_IGN);
	const char *seconds = getenv("DELIMA_LIBRARY_TX_REVIEW_SECONDS");
	if (seconds) {
		long value = strtol(seconds, NULL, 10);
		if (value >= 5 && value <= 3600)
			g_review_seconds = (unsigned)value;
	}
	GError *error = NULL;
	g_authority = polkit_authority_get_sync(NULL, &error);
	if (!g_authority)
		log_msg("polkit authority unavailable: %s", error ? error->message : "unknown");

	if (sd_event_default(&g_event) < 0) {
		log_msg("cannot create an event loop");
		return 1;
	}
	sd_bus *bus = NULL;
	if (sd_bus_default_system(&bus) < 0) {
		log_msg("cannot connect to the system bus");
		return 1;
	}
	sd_bus_slot *slot = NULL;
	static const sd_bus_vtable vtable[] = {
		SD_BUS_VTABLE_START(0),
		SD_BUS_METHOD("Prepare", "sas", "(sssss)", method_prepare, SD_BUS_VTABLE_UNPRIVILEGED),
		SD_BUS_METHOD("Commit", "s", "(ss)", method_commit, SD_BUS_VTABLE_UNPRIVILEGED),
		SD_BUS_METHOD("Cancel", "s", "b", method_cancel, SD_BUS_VTABLE_UNPRIVILEGED),
		SD_BUS_VTABLE_END,
	};
	if (sd_bus_add_object_vtable(bus, &slot, OBJECT_PATH, INTERFACE, vtable, NULL) < 0) {
		log_msg("cannot register the transaction interface");
		return 1;
	}
	int r = sd_bus_request_name(bus, BUS_NAME, 0);
	if (r < 0) {
		log_msg("cannot own %s: %s", BUS_NAME, strerror(-r));
		return 1;
	}
	sd_bus_attach_event(bus, g_event, SD_EVENT_PRIORITY_NORMAL);
	struct sigaction stop = {0};
	stop.sa_handler = on_stop_signal;
	sigemptyset(&stop.sa_mask);
	sigaction(SIGTERM, &stop, NULL);
	sigaction(SIGINT, &stop, NULL);
	uint64_t now = 0;
	sd_event_now(g_event, CLOCK_MONOTONIC, &now);
	sd_event_add_time(g_event, NULL, CLOCK_MONOTONIC, now + 200000, 0, on_stop_poll, NULL);
	log_msg("ready as %s (review window %u s)", BUS_NAME, g_review_seconds);
	r = sd_event_loop(g_event);
	log_msg("event loop finished (%d)", r);
	return r < 0;
}
