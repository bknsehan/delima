/*
 * Native package transaction engine for DELIMA Library.
 *
 * Adapted from the tested libalpm prototype (reports/delima-library-native-
 * transactions.md): resolve -> prepare -> review -> digest check -> commit on
 * one handle, with every libalpm question answered deterministically.
 */
#define _GNU_SOURCE
#include "tx.h"

#include <alpm.h>
#include <errno.h>
#include <fcntl.h>
#include <fnmatch.h>
#include <openssl/sha.h>
#include <signal.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/wait.h>
#include <unistd.h>

#define MAX_REPOS 64
#define MAX_LISTS 16
#define MAX_SERVERS 256
#define MAX_STR 4096

static char g_err[MAX_STR];

/* ---- distro configuration ---------------------------------------------- */

struct repo {
	char name[128];
	char *servers[MAX_SERVERS];
	int nservers;
	int siglevel;
	int has_siglevel;
};

struct cfg {
	char root[512], dbpath[512], gpgdir[512], logfile[512], download_user[128];
	char *cachedirs[MAX_LISTS];
	int ncachedir;
	char *hookdirs[MAX_LISTS];
	int nhookdir;
	char arch[16][32];
	int narch;
	int siglevel, local_siglevel;
	unsigned int parallel_downloads;
	unsigned short disable_dl_timeout;
	char *noupgrade[MAX_LISTS * 4];
	int nnoupgrade;
	char *noextract[MAX_LISTS * 4];
	int nnoextract;
	char *ignorepkg[MAX_LISTS * 4];
	int nignorepkg;
	char *ignoregroup[MAX_LISTS * 4];
	int nignoregroup;
	struct repo repos[MAX_REPOS];
	int nrepos;
};

static void set_err(const char *fmt, ...)
{
	va_list ap;
	va_start(ap, fmt);
	vsnprintf(g_err, sizeof g_err, fmt, ap);
	va_end(ap);
}

static char *trim(char *s)
{
	while (*s == ' ' || *s == '\t')
		s++;
	char *e = s + strlen(s);
	while (e > s && (e[-1] == ' ' || e[-1] == '\t' || e[-1] == '\r' || e[-1] == '\n'))
		*--e = 0;
	return s;
}

static int parse_siglevel_tokens(int *level, const char *value)
{
	int found = 0;
	char buf[MAX_STR];
	snprintf(buf, sizeof buf, "%s", value);
	for (char *tok = strtok(buf, " \t\r\n"); tok; tok = strtok(NULL, " \t\r\n")) {
		found = 1;
		if (!strcasecmp(tok, "Never")) {
			*level = 0;
		} else if (!strcasecmp(tok, "Optional")) {
			*level |= ALPM_SIG_PACKAGE | ALPM_SIG_PACKAGE_OPTIONAL |
				  ALPM_SIG_DATABASE | ALPM_SIG_DATABASE_OPTIONAL;
		} else if (!strcasecmp(tok, "Required")) {
			*level |= ALPM_SIG_PACKAGE | ALPM_SIG_DATABASE;
			*level &= ~(ALPM_SIG_PACKAGE_OPTIONAL | ALPM_SIG_DATABASE_OPTIONAL);
		} else if (!strcasecmp(tok, "PackageNever")) {
			*level &= ~(ALPM_SIG_PACKAGE | ALPM_SIG_PACKAGE_OPTIONAL |
				    ALPM_SIG_PACKAGE_MARGINAL_OK | ALPM_SIG_PACKAGE_UNKNOWN_OK);
		} else if (!strcasecmp(tok, "PackageRequired")) {
			*level |= ALPM_SIG_PACKAGE;
			*level &= ~ALPM_SIG_PACKAGE_OPTIONAL;
		} else if (!strcasecmp(tok, "PackageOptional")) {
			*level |= ALPM_SIG_PACKAGE | ALPM_SIG_PACKAGE_OPTIONAL;
		} else if (!strcasecmp(tok, "PackageTrustedOnly")) {
			*level &= ~(ALPM_SIG_PACKAGE_MARGINAL_OK | ALPM_SIG_PACKAGE_UNKNOWN_OK);
		} else if (!strcasecmp(tok, "PackageTrustAll") || !strcasecmp(tok, "PackageAll")) {
			*level |= ALPM_SIG_PACKAGE_MARGINAL_OK | ALPM_SIG_PACKAGE_UNKNOWN_OK;
		} else if (!strcasecmp(tok, "DatabaseNever")) {
			*level &= ~(ALPM_SIG_DATABASE | ALPM_SIG_DATABASE_OPTIONAL |
				    ALPM_SIG_DATABASE_MARGINAL_OK | ALPM_SIG_DATABASE_UNKNOWN_OK);
		} else if (!strcasecmp(tok, "DatabaseRequired")) {
			*level |= ALPM_SIG_DATABASE;
			*level &= ~ALPM_SIG_DATABASE_OPTIONAL;
		} else if (!strcasecmp(tok, "DatabaseOptional")) {
			*level |= ALPM_SIG_DATABASE | ALPM_SIG_DATABASE_OPTIONAL;
		} else if (!strcasecmp(tok, "DatabaseTrustedOnly")) {
			*level &= ~(ALPM_SIG_DATABASE_MARGINAL_OK | ALPM_SIG_DATABASE_UNKNOWN_OK);
		} else if (!strcasecmp(tok, "DatabaseTrustAll") || !strcasecmp(tok, "DatabaseAll")) {
			*level |= ALPM_SIG_DATABASE_MARGINAL_OK | ALPM_SIG_DATABASE_UNKNOWN_OK;
		} else if (!strcasecmp(tok, "TrustAll")) {
			*level |= ALPM_SIG_PACKAGE_MARGINAL_OK | ALPM_SIG_PACKAGE_UNKNOWN_OK |
				  ALPM_SIG_DATABASE_MARGINAL_OK | ALPM_SIG_DATABASE_UNKNOWN_OK;
		}
	}
	return found;
}

typedef void (*line_cb)(const char *line, void *ctx);

/* Run /usr/bin/pacman-conf without a shell so pacman's own parser handles
 * Include globs, Architecture=auto, $repo/$arch/$arch_v3 expansion and
 * SigLevel normalization identically to pacman. */
static int run_pacman_conf(const char *const *argv, line_cb cb, void *ctx)
{
	int pfd[2];
	if (pipe2(pfd, O_CLOEXEC) < 0)
		return -1;
	pid_t pid = fork();
	if (pid < 0) {
		close(pfd[0]);
		close(pfd[1]);
		return -1;
	}
	if (pid == 0) {
		dup2(pfd[1], STDOUT_FILENO);
		int devnull = open("/dev/null", O_WRONLY | O_CLOEXEC);
		if (devnull >= 0) {
			dup2(devnull, STDERR_FILENO);
			close(devnull);
		}
		close(pfd[0]);
		close(pfd[1]);
		execv("/usr/bin/pacman-conf", (char *const *)argv);
		_exit(127);
	}
	close(pfd[1]);
	FILE *f = fdopen(pfd[0], "r");
	int lines = 0;
	if (f) {
		char line[MAX_STR];
		while (fgets(line, sizeof line, f)) {
			char *s = trim(line);
			if (!*s)
				continue;
			cb(s, ctx);
			lines++;
		}
		fclose(f);
	} else {
		close(pfd[0]);
	}
	int status = 0;
	while (waitpid(pid, &status, 0) < 0 && errno == EINTR) {
	}
	if (!WIFEXITED(status) || WEXITSTATUS(status) != 0)
		return -1;
	return lines;
}

struct str_list_ctx {
	char **list;
	int *count;
	int cap;
};

static void cb_append_str(const char *line, void *ctx)
{
	struct str_list_ctx *s = ctx;
	if (*s->count < s->cap)
		s->list[(*s->count)++] = strdup(line);
}

struct single_str_ctx {
	char *buf;
	size_t len;
};

static void cb_set_str(const char *line, void *ctx)
{
	struct single_str_ctx *s = ctx;
	snprintf(s->buf, s->len, "%s", line);
}

static void cb_append_arch(const char *line, void *ctx)
{
	struct cfg *c = ctx;
	if (c->narch < 16)
		snprintf(c->arch[c->narch++], sizeof c->arch[0], "%s", line);
}

struct sig_ctx {
	int level;
	int seen;
};

static void cb_siglevel(const char *line, void *ctx)
{
	struct sig_ctx *s = ctx;
	if (parse_siglevel_tokens(&s->level, line))
		s->seen = 1;
}

static void cb_parallel(const char *line, void *ctx)
{
	struct cfg *c = ctx;
	long v = strtol(line, NULL, 10);
	if (v > 0 && v <= 64)
		c->parallel_downloads = (unsigned int)v;
}

static void cb_repo_name(const char *line, void *ctx)
{
	struct cfg *c = ctx;
	if (c->nrepos >= MAX_REPOS)
		return;
	struct repo *r = &c->repos[c->nrepos++];
	memset(r, 0, sizeof *r);
	snprintf(r->name, sizeof r->name, "%s", line);
}

static void load_str_key(const char *key, char *buf, size_t len)
{
	struct single_str_ctx ctx = { buf, len };
	const char *const argv[] = { "pacman-conf", key, NULL };
	(void)run_pacman_conf(argv, cb_set_str, &ctx);
}

static void load_list_key(const char *key, char **list, int *count, int cap)
{
	struct str_list_ctx ctx = { list, count, cap };
	const char *const argv[] = { "pacman-conf", key, NULL };
	(void)run_pacman_conf(argv, cb_append_str, &ctx);
}

static void ensure_trailing_slash(char *path, size_t len)
{
	size_t n = strlen(path);
	if (n > 0 && path[n - 1] != '/' && n + 1 < len) {
		path[n] = '/';
		path[n + 1] = 0;
	}
}

static void cfg_defaults(struct cfg *c)
{
	memset(c, 0, sizeof *c);
	snprintf(c->root, sizeof c->root, "/");
	snprintf(c->dbpath, sizeof c->dbpath, "/var/lib/pacman/");
	snprintf(c->gpgdir, sizeof c->gpgdir, "/etc/pacman.d/gnupg/");
	snprintf(c->logfile, sizeof c->logfile, "/var/log/pacman.log");
	/* pacman's compiled defaults: Required DatabaseOptional. */
	c->siglevel = ALPM_SIG_PACKAGE | ALPM_SIG_DATABASE_OPTIONAL;
	c->local_siglevel = ALPM_SIG_PACKAGE_OPTIONAL;
}

static void cfg_load(struct cfg *c)
{
	cfg_defaults(c);
	load_str_key("RootDir", c->root, sizeof c->root);
	load_str_key("DBPath", c->dbpath, sizeof c->dbpath);
	load_str_key("GPGDir", c->gpgdir, sizeof c->gpgdir);
	load_str_key("LogFile", c->logfile, sizeof c->logfile);
	load_str_key("DownloadUser", c->download_user, sizeof c->download_user);
	ensure_trailing_slash(c->root, sizeof c->root);
	ensure_trailing_slash(c->dbpath, sizeof c->dbpath);
	ensure_trailing_slash(c->gpgdir, sizeof c->gpgdir);

	load_list_key("CacheDir", c->cachedirs, &c->ncachedir, MAX_LISTS);
	load_list_key("HookDir", c->hookdirs, &c->nhookdir, MAX_LISTS);
	load_list_key("NoUpgrade", c->noupgrade, &c->nnoupgrade, MAX_LISTS * 4);
	load_list_key("NoExtract", c->noextract, &c->nnoextract, MAX_LISTS * 4);
	load_list_key("IgnorePkg", c->ignorepkg, &c->nignorepkg, MAX_LISTS * 4);
	load_list_key("IgnoreGroup", c->ignoregroup, &c->nignoregroup, MAX_LISTS * 4);

	{
		const char *const argv[] = { "pacman-conf", "Architecture", NULL };
		(void)run_pacman_conf(argv, cb_append_arch, c);
	}
	{
		struct sig_ctx s = { 0, 0 };
		const char *const argv[] = { "pacman-conf", "SigLevel", NULL };
		if (run_pacman_conf(argv, cb_siglevel, &s) > 0 && s.seen)
			c->siglevel = s.level;
	}
	{
		struct sig_ctx s = { 0, 0 };
		const char *const argv[] = { "pacman-conf", "LocalFileSigLevel", NULL };
		if (run_pacman_conf(argv, cb_siglevel, &s) > 0 && s.seen)
			c->local_siglevel = s.level;
	}
	{
		const char *const argv[] = { "pacman-conf", "ParallelDownloads", NULL };
		(void)run_pacman_conf(argv, cb_parallel, c);
	}
	{
		struct single_str_ctx ctx = { NULL, 0 };
		const char *const argv[] = { "pacman-conf", "DisableDownloadTimeout", NULL };
		char dummy[64] = "";
		ctx.buf = dummy;
		ctx.len = sizeof dummy;
		if (run_pacman_conf(argv, cb_set_str, &ctx) > 0)
			c->disable_dl_timeout = 1;
	}
	{
		const char *const argv[] = { "pacman-conf", "--repo-list", NULL };
		(void)run_pacman_conf(argv, cb_repo_name, c);
	}
	for (int i = 0; i < c->nrepos; i++) {
		struct repo *r = &c->repos[i];
		char arg[160];
		snprintf(arg, sizeof arg, "--repo=%s", r->name);
		{
			struct str_list_ctx sctx = { r->servers, &r->nservers, MAX_SERVERS };
			const char *const argv[] = { "pacman-conf", arg, "Server", NULL };
			(void)run_pacman_conf(argv, cb_append_str, &sctx);
		}
		{
			struct sig_ctx s = { 0, 0 };
			const char *const argv[] = { "pacman-conf", arg, "SigLevel", NULL };
			if (run_pacman_conf(argv, cb_siglevel, &s) > 0 && s.seen) {
				r->siglevel = s.level;
				r->has_siglevel = 1;
			}
		}
	}
}

static void cfg_free(struct cfg *c)
{
	for (int i = 0; i < c->ncachedir; i++) free(c->cachedirs[i]);
	for (int i = 0; i < c->nhookdir; i++) free(c->hookdirs[i]);
	for (int i = 0; i < c->nnoupgrade; i++) free(c->noupgrade[i]);
	for (int i = 0; i < c->nnoextract; i++) free(c->noextract[i]);
	for (int i = 0; i < c->nignorepkg; i++) free(c->ignorepkg[i]);
	for (int i = 0; i < c->nignoregroup; i++) free(c->ignoregroup[i]);
	for (int i = 0; i < c->nrepos; i++) {
		for (int j = 0; j < c->repos[i].nservers; j++)
			free(c->repos[i].servers[j]);
	}
	memset(c, 0, sizeof *c);
}

int tx_check_config(void)
{
	struct cfg c;
	cfg_load(&c);
	printf("root=%s dbpath=%s gpgdir=%s logfile=%s\n", c.root, c.dbpath, c.gpgdir, c.logfile);
	printf("download_user=%s parallel=%u disable_dl_timeout=%u\n",
	       c.download_user, c.parallel_downloads, (unsigned)c.disable_dl_timeout);
	printf("siglevel=0x%x local_siglevel=0x%x\n", c.siglevel, c.local_siglevel);
	printf("arch:");
	for (int i = 0; i < c.narch; i++)
		printf(" %s", c.arch[i]);
	printf("\nrepos=%d\n", c.nrepos);
	for (int i = 0; i < c.nrepos; i++) {
		struct repo *r = &c.repos[i];
		printf("  %s servers=%d has_siglevel=%d siglevel=0x%x first=%s\n",
		       r->name, r->nservers, r->has_siglevel, r->siglevel,
		       r->nservers > 0 ? r->servers[0] : "<none>");
	}
	int rc = c.nrepos > 0 ? 0 : 1;
	cfg_free(&c);
	return rc;
}

/* ---- hashing ------------------------------------------------------------ */

static void sha_add_str(SHA256_CTX *s, const char *v)
{
	SHA256_Update(s, v, strlen(v));
}

static void hash_file(SHA256_CTX *s, const char *path)
{
	sha_add_str(s, path);
	int fd = open(path, O_RDONLY);
	if (fd < 0) {
		sha_add_str(s, "<missing>");
		return;
	}
	char buf[65536];
	ssize_t n;
	while ((n = read(fd, buf, sizeof buf)) > 0)
		SHA256_Update(s, buf, (size_t)n);
	close(fd);
}

static void sha_hex(SHA256_CTX *s, char out[65])
{
	unsigned char md[SHA256_DIGEST_LENGTH];
	SHA256_Final(md, s);
	for (int i = 0; i < SHA256_DIGEST_LENGTH; i++)
		sprintf(out + i * 2, "%02x", md[i]);
	out[64] = 0;
}

static int cmp_str(const void *a, const void *b)
{
	return strcmp(*(char *const *)a, *(char *const *)b);
}

/* ---- libalpm ------------------------------------------------------------ */

static void logcb(void *ctx, alpm_loglevel_t level, const char *fmt, va_list args)
{
	(void)ctx;
	if (level != ALPM_LOG_WARNING && level != ALPM_LOG_ERROR)
		return;
	char text[MAX_STR];
	vsnprintf(text, sizeof text, fmt, args);
	fprintf(stderr, "libalpm: %s\n", text);
}

static int g_blocked;
static volatile sig_atomic_t g_interrupted;
static alpm_handle_t *g_committing;

static void questioncb(void *ctx, alpm_question_t *q)
{
	(void)ctx;
	g_blocked++;
	switch (q->type) {
	case ALPM_QUESTION_REPLACE_PKG:
		/* A reviewed replacement is applied and reported; pacman's default
		 * answer to "replace package?" is yes. */
		q->replace.replace = 1;
		break;
	case ALPM_QUESTION_INSTALL_IGNOREPKG:
		q->install_ignorepkg.install = 0;
		break;
	case ALPM_QUESTION_CONFLICT_PKG:
		q->conflict.remove = 0;
		break;
	case ALPM_QUESTION_CORRUPTED_PKG:
		q->corrupted.remove = 0;
		break;
	case ALPM_QUESTION_REMOVE_PKGS:
		q->remove_pkgs.skip = 0;
		break;
	case ALPM_QUESTION_SELECT_PROVIDER:
		/* Deterministic: the first provider, which the review lists. */
		q->select_provider.use_index = 0;
		break;
	case ALPM_QUESTION_IMPORT_KEY:
		q->import_key.import = 0;
		break;
	default:
		break;
	}
}

static void on_commit_signal(int sig)
{
	(void)sig;
	g_interrupted = 1;
	if (g_committing)
		alpm_trans_interrupt(g_committing);
}

static void install_commit_handlers(struct sigaction *old_term, struct sigaction *old_int)
{
	struct sigaction sa = {0};
	sa.sa_handler = on_commit_signal;
	sigemptyset(&sa.sa_mask);
	sa.sa_flags = 0;
	sigaction(SIGTERM, &sa, old_term);
	sigaction(SIGINT, &sa, old_int);
}

static void restore_commit_handlers(const struct sigaction *old_term, const struct sigaction *old_int)
{
	sigaction(SIGTERM, old_term, NULL);
	sigaction(SIGINT, old_int, NULL);
}

static alpm_handle_t *open_handle(struct cfg *c)
{
	alpm_errno_t err = 0;
	alpm_handle_t *h = alpm_initialize(c->root, c->dbpath, &err);
	if (!h) {
		set_err("alpm_initialize: %s", alpm_strerror(err));
		return NULL;
	}
	alpm_option_set_logcb(h, logcb, NULL);
	alpm_option_set_logfile(h, c->logfile);
	alpm_option_set_gpgdir(h, c->gpgdir);
	/* Add to libalpm's defaults instead of replacing them so package-shipped
	 * hooks and the distro cache keep working. */
	for (int i = 0; i < c->ncachedir; i++)
		alpm_option_add_cachedir(h, c->cachedirs[i]);
	for (int i = 0; i < c->nhookdir; i++)
		alpm_option_add_hookdir(h, c->hookdirs[i]);
	for (int i = 0; i < c->nignorepkg; i++)
		alpm_option_add_ignorepkg(h, c->ignorepkg[i]);
	for (int i = 0; i < c->nignoregroup; i++)
		alpm_option_add_ignoregroup(h, c->ignoregroup[i]);
	for (int i = 0; i < c->nnoupgrade; i++)
		alpm_option_add_noupgrade(h, c->noupgrade[i]);
	for (int i = 0; i < c->nnoextract; i++)
		alpm_option_add_noextract(h, c->noextract[i]);
	alpm_option_set_default_siglevel(h, c->siglevel);
	alpm_option_set_local_file_siglevel(h, c->local_siglevel);
	if (c->parallel_downloads > 0)
		alpm_option_set_parallel_downloads(h, c->parallel_downloads);
	if (c->disable_dl_timeout)
		alpm_option_set_disable_dl_timeout(h, 1);
	if (c->download_user[0])
		alpm_option_set_sandboxuser(h, c->download_user);
	if (c->narch) {
		alpm_list_t *a = NULL;
		for (int i = 0; i < c->narch; i++)
			a = alpm_list_add(a, strdup(c->arch[i]));
		alpm_option_set_architectures(h, a);
	}
	for (struct repo *r = c->repos; r < c->repos + c->nrepos; r++) {
		int sig = r->has_siglevel ? r->siglevel : ALPM_SIG_USE_DEFAULT;
		alpm_db_t *db = alpm_register_syncdb(h, r->name, sig);
		if (!db) {
			set_err("register %s: %s", r->name, alpm_strerror(alpm_errno(h)));
			alpm_release(h);
			return NULL;
		}
		if (r->nservers) {
			alpm_list_t *servers = NULL;
			for (int i = 0; i < r->nservers; i++)
				servers = alpm_list_add(servers, strdup(r->servers[i]));
			alpm_db_set_servers(db, servers);
		}
	}
	return h;
}

static void snapshot_hash(alpm_handle_t *h, char out[65])
{
	alpm_list_t *pkgs = alpm_db_get_pkgcache(alpm_get_localdb(h));
	size_t count = alpm_list_count(pkgs);
	char **lines = calloc(count + 1, sizeof *lines);
	int n = 0;
	for (alpm_list_t *i = pkgs; i; i = i->next) {
		alpm_pkg_t *p = i->data;
		char *line = NULL;
		if (asprintf(&line, "%s\t%s\t%d", alpm_pkg_get_name(p), alpm_pkg_get_version(p),
			     alpm_pkg_get_reason(p)) < 0)
			continue;
		lines[n++] = line;
	}
	qsort(lines, n, sizeof *lines, cmp_str);
	SHA256_CTX s;
	SHA256_Init(&s);
	for (int i = 0; i < n; i++) {
		sha_add_str(&s, lines[i]);
		sha_add_str(&s, "\n");
		free(lines[i]);
	}
	free(lines);
	sha_hex(&s, out);
}

static void inputs_hash(struct cfg *c, alpm_handle_t *h, char out[65])
{
	SHA256_CTX s;
	SHA256_Init(&s);
	for (alpm_list_t *i = alpm_get_syncdbs(h); i; i = i->next) {
		alpm_db_t *db = i->data;
		char path[1200];
		snprintf(path, sizeof path, "%ssync/%s.db", c->dbpath, alpm_db_get_name(db));
		sha_add_str(&s, alpm_db_get_name(db));
		hash_file(&s, path);
	}
	sha_hex(&s, out);
}

/* ---- plan --------------------------------------------------------------- */

struct plan {
	char **lines;
	int count;
	char digest[65];
	char state[65];
	char inputs[65];
};

struct replaces {
	const char *name;
	const char *version;
	const char *repo;
};

static int add_operation(struct plan *p, const char *fmt, ...)
{
	va_list ap;
	va_start(ap, fmt);
	char *line = NULL;
	if (vasprintf(&line, fmt, ap) >= 0) {
		char **grown = realloc(p->lines, (size_t)(p->count + 1) * sizeof *grown);
		if (grown) {
			p->lines = grown;
			p->lines[p->count++] = line;
			va_end(ap);
			return 0;
		}
		free(line);
	}
	va_end(ap);
	return -1;
}

/* Finds the added package that replaces `name`, if any. */
static int replacer_for(alpm_list_t *adds, const char *name, struct replaces *out)
{
	for (alpm_list_t *i = adds; i; i = i->next) {
		alpm_pkg_t *pkg = i->data;
		for (alpm_list_t *r = alpm_pkg_get_replaces(pkg); r; r = r->next) {
			alpm_depend_t *dep = r->data;
			if (strcmp(dep->name, name))
				continue;
			alpm_db_t *db = alpm_pkg_get_db(pkg);
			out->name = alpm_pkg_get_name(pkg);
			out->version = alpm_pkg_get_version(pkg);
			out->repo = db ? alpm_db_get_name(db) : "-";
			return 1;
		}
	}
	return 0;
}

static void hash_operations(struct plan *p)
{
	qsort(p->lines, p->count, sizeof *p->lines, cmp_str);
	SHA256_CTX s;
	SHA256_Init(&s);
	for (int i = 0; i < p->count; i++) {
		sha_add_str(&s, p->lines[i]);
		sha_add_str(&s, "\n");
	}
	sha_add_str(&s, p->state);
	sha_add_str(&s, p->inputs);
	sha_hex(&s, p->digest);
}

struct removal_check {
	alpm_list_t *packages;
	const char *blocked;
};

static void check_hold(const char *pattern, void *ctx)
{
	struct removal_check *check = ctx;
	for (alpm_list_t *i = check->packages; i; i = i->next) {
		const char *name = alpm_pkg_get_name(i->data);
		if (!fnmatch(pattern, name, 0))
			check->blocked = name;
	}
}

/* Check replacements as well as explicit removals. Never offer a cascade,
 * dependency override or removal of the running desktop from Library. */
static int check_removals(alpm_handle_t *h)
{
	struct removal_check check = {alpm_trans_get_remove(h), NULL};
	if (!check.packages)
		return 0;
	const char *const argv[] = {"pacman-conf", "HoldPkg", NULL};
	if (run_pacman_conf(argv, check_hold, &check) < 0) {
		set_err("Blocked: could not verify pacman HoldPkg settings.");
		return -1;
	}
	check_hold("delima-desktop", &check);
	if (check.blocked) {
		set_err("Blocked: %s is protected against removal.", check.blocked);
		return -1;
	}
	return 0;
}

static int describe_removal(struct plan *p, alpm_pkg_t *pkg)
{
	alpm_list_t *users = alpm_pkg_compute_optionalfor(pkg);
	char reason[MAX_STR] = "";
	for (alpm_list_t *i = users; i; i = i->next) {
		size_t used = strlen(reason);
		snprintf(reason + used, sizeof reason - used, "%s%s", used ? ", " : "",
			 (char *)i->data);
		free(i->data);
	}
	alpm_list_free(users);
	return add_operation(p, "remove\t%s\t%s\t-\t-\t-\t%s", alpm_pkg_get_name(pkg),
			     alpm_pkg_get_version(pkg), *reason ? reason : "-");
}

static int build_plan(struct cfg *c, alpm_handle_t *h, struct plan *p)
{
	memset(p, 0, sizeof *p);
	snapshot_hash(h, p->state);
	inputs_hash(c, h, p->inputs);
	alpm_db_t *local = alpm_get_localdb(h);
	alpm_list_t *adds = alpm_trans_get_add(h);
	for (alpm_list_t *i = adds; i; i = i->next) {
		alpm_pkg_t *np = i->data;
		const char *name = alpm_pkg_get_name(np);
		const char *version = alpm_pkg_get_version(np);
		const char *repo = alpm_pkg_get_db(np) ? alpm_db_get_name(alpm_pkg_get_db(np)) : "-";
		alpm_pkg_t *op = alpm_db_get_pkg(local, name);
		if (!op) {
			const char *reason = alpm_pkg_get_reason(np) == ALPM_PKG_REASON_DEPEND
						     ? "dependency"
						     : "explicit";
			if (add_operation(p, "add\t%s\t-\t%s\t%s\t%s\t%s", name, name, version,
					  repo, reason) < 0)
				goto fail;
			continue;
		}
		const char *old = alpm_pkg_get_version(op);
		int cmp = alpm_pkg_vercmp(version, old);
		const char *kind = cmp > 0 ? "upgrade" : cmp < 0 ? "downgrade" : "reinstall";
		if (add_operation(p, "%s\t%s\t%s\t%s\t%s\t%s\t-", kind, name, old, name, version,
				  repo) < 0)
			goto fail;
	}
	for (alpm_list_t *i = alpm_trans_get_remove(h); i; i = i->next) {
		alpm_pkg_t *op = i->data;
		struct replaces r = {0};
		const char *name = alpm_pkg_get_name(op);
		if (replacer_for(adds, name, &r)) {
			if (add_operation(p, "replace\t%s\t%s\t%s\t%s\t%s\t-", name,
					  alpm_pkg_get_version(op), r.name, r.version, r.repo) < 0)
				goto fail;
		} else if (describe_removal(p, op) < 0) {
			goto fail;
		}
	}
	hash_operations(p);
	return 0;
fail:
	set_err("out of memory building the resolved operation list");
	return -1;
}

static void plan_free(struct plan *p)
{
	for (int i = 0; i < p->count; i++)
		free(p->lines[i]);
	free(p->lines);
	memset(p, 0, sizeof *p);
}

static char *plan_text(struct plan *p)
{
	size_t len = 1;
	for (int i = 0; i < p->count; i++)
		len += strlen(p->lines[i]) + 1;
	char *text = malloc(len);
	if (!text)
		return NULL;
	text[0] = 0;
	for (int i = 0; i < p->count; i++) {
		strcat(text, p->lines[i]);
		if (i + 1 < p->count)
			strcat(text, "\n");
	}
	return text;
}

/* ---- session ------------------------------------------------------------ */

struct session {
	int open;
	struct cfg cfg;
	alpm_handle_t *handle;
	struct plan plan;
	char *text;
};

static struct session g_session;

static void session_release(void)
{
	if (!g_session.open)
		return;
	alpm_trans_release(g_session.handle);
	alpm_release(g_session.handle);
	plan_free(&g_session.plan);
	cfg_free(&g_session.cfg);
	free(g_session.text);
	g_session.text = NULL;
	g_session.handle = NULL;
	g_session.open = 0;
}

int tx_session_open_state(void)
{
	return g_session.open;
}

const char *tx_plan_text(void)
{
	return g_session.text ? g_session.text : "";
}

const char *tx_digest(void)
{
	return g_session.plan.digest;
}

const char *tx_state(void)
{
	return g_session.plan.state;
}

size_t tx_operation_count(void)
{
	return (size_t)g_session.plan.count;
}

void tx_session_close(void)
{
	session_release();
}

static int add_targets(alpm_handle_t *h, const char *const *packages, int count)
{
	for (int i = 0; i < count; i++) {
		int dup = 0;
		for (int j = 0; j < i; j++) {
			if (!strcmp(packages[i], packages[j])) {
				dup = 1;
				break;
			}
		}
		if (dup)
			continue;
		alpm_pkg_t *pkg = NULL;
		for (alpm_list_t *db = alpm_get_syncdbs(h); db && !pkg; db = db->next)
			pkg = alpm_db_get_pkg(db->data, packages[i]);
		if (!pkg) {
			alpm_list_t *all = NULL;
			for (alpm_list_t *db = alpm_get_syncdbs(h); db; db = db->next)
				all = alpm_list_join(all, alpm_list_copy(alpm_db_get_pkgcache(db->data)));
			pkg = alpm_find_satisfier(all, packages[i]);
			alpm_list_free(all);
		}
		if (!pkg) {
			set_err("package not found in any sync database: %s", packages[i]);
			return -1;
		}
		if (alpm_add_pkg(h, pkg) < 0) {
			set_err("add %s: %s", packages[i], alpm_strerror(alpm_errno(h)));
			return -1;
		}
	}
	return 0;
}

static int remove_targets(alpm_handle_t *h, const char *const *names, int count)
{
	for (int i = 0; i < count; i++) {
		alpm_pkg_t *pkg = alpm_db_get_pkg(alpm_get_localdb(h), names[i]);
		if (!pkg) {
			set_err("%s is no longer installed. Refresh Library.", names[i]);
			return -1;
		}
		if (alpm_remove_pkg(h, pkg) < 0) {
			set_err("Cannot remove %s: %s", names[i], alpm_strerror(alpm_errno(h)));
			return -1;
		}
	}
	return 0;
}

static void explain_failure(alpm_errno_t error, alpm_list_t *data)
{
	set_err("Blocked: %s", alpm_strerror(error));
	for (alpm_list_t *i = data; i; i = i->next) {
		size_t n = strlen(g_err);
		if (error == ALPM_ERR_UNSATISFIED_DEPS) {
			alpm_depmissing_t *dep = i->data;
			char *text = alpm_dep_compute_string(dep->depend);
			snprintf(g_err + n, sizeof g_err - n, "\n%s requires %s.", dep->target,
				 text ? text : dep->depend->name);
			free(text);
			alpm_depmissing_free(dep);
		} else if (error == ALPM_ERR_CONFLICTING_DEPS) {
			alpm_conflict_t *pair = i->data;
			snprintf(g_err + n, sizeof g_err - n, "\n%s conflicts with %s.",
				 alpm_pkg_get_name(pair->package1),
				 alpm_pkg_get_name(pair->package2));
			alpm_conflict_free(pair);
		} else if (error == ALPM_ERR_FILE_CONFLICTS) {
			alpm_fileconflict_t *file = i->data;
			snprintf(g_err + n, sizeof g_err - n, "\n%s conflicts with %s.",
				 file->target, file->file);
			alpm_fileconflict_free(file);
		}
	}
}

int tx_session_open(const char *mode, const char *const *packages, int count,
		    char *err, size_t errlen)
{
	if (g_session.open) {
		snprintf(err, errlen, "a transaction is already prepared");
		return TX_ERROR;
	}
	cfg_load(&g_session.cfg);
	struct cfg *c = &g_session.cfg;
	alpm_handle_t *h = open_handle(c);
	if (!h) {
		snprintf(err, errlen, "%s", g_err);
		cfg_free(c);
		return TX_ERROR;
	}
	alpm_option_set_questioncb(h, questioncb, NULL);
	g_blocked = 0;
	int removing = !strcmp(mode, "remove");
	if (!removing) {
		/* Refresh live sync databases before both full system upgrades and
		 * package installs so resolved plans match current repo metadata. */
		alpm_list_t *syncdbs = alpm_get_syncdbs(h);
		if (!syncdbs) {
			snprintf(err, errlen, "no sync repositories configured in pacman.conf");
			alpm_release(h);
			cfg_free(c);
			return TX_ERROR;
		}
		int rc = alpm_db_update(h, syncdbs, 0);
		if (rc < 0) {
			snprintf(err, errlen, "sync database refresh failed: %s",
				 alpm_strerror(alpm_errno(h)));
			alpm_release(h);
			cfg_free(c);
			return TX_ERROR;
		}
	}
	if (alpm_trans_init(h, 0) < 0) {
		snprintf(err, errlen, "unable to lock the package database: %s",
			 alpm_strerror(alpm_errno(h)));
		alpm_release(h);
		cfg_free(c);
		return TX_ERROR;
	}
	int rc = 0;
	if (!strcmp(mode, "install") && add_targets(h, packages, count) < 0)
		rc = -1;
	if (removing)
		rc = remove_targets(h, packages, count);
	if (!rc && !removing && alpm_sync_sysupgrade(h, 0) < 0) {
		set_err("resolve system upgrade: %s", alpm_strerror(alpm_errno(h)));
		rc = -1;
	}
	alpm_list_t *data = NULL;
	if (!rc && alpm_trans_prepare(h, &data) < 0) {
		explain_failure(alpm_errno(h), data);
		rc = -1;
	}
	alpm_list_free(data);
	if (!rc) rc = check_removals(h);
	if (rc < 0) {
		snprintf(err, errlen, "%s", g_err[0] ? g_err : "transaction prepare failed");
		alpm_trans_release(h);
		alpm_release(h);
		cfg_free(c);
		return TX_ERROR;
	}
	if (build_plan(c, h, &g_session.plan) < 0) {
		snprintf(err, errlen, "%s", g_err);
		alpm_trans_release(h);
		alpm_release(h);
		cfg_free(c);
		return TX_ERROR;
	}
	if (g_session.plan.count == 0) {
		plan_free(&g_session.plan);
		alpm_trans_release(h);
		alpm_release(h);
		cfg_free(c);
		return TX_EMPTY;
	}
	g_session.text = plan_text(&g_session.plan);
	if (!g_session.text) {
		snprintf(err, errlen, "out of memory");
		plan_free(&g_session.plan);
		alpm_trans_release(h);
		alpm_release(h);
		cfg_free(c);
		return TX_ERROR;
	}
	g_session.handle = h;
	g_session.open = 1;
	return TX_OK;
}

int tx_commit_session(char *err, size_t errlen)
{
	if (!g_session.open) {
		snprintf(err, errlen, "no prepared transaction");
		return TX_ERROR;
	}
	struct plan check;
	if (check_removals(g_session.handle) < 0 || build_plan(&g_session.cfg, g_session.handle, &check) < 0) {
		snprintf(err, errlen, "%s", g_err);
		return TX_ERROR;
	}
	if (strcmp(check.digest, g_session.plan.digest)) {
		plan_free(&check);
		snprintf(err, errlen, "plan changed after review");
		return TX_CHANGED;
	}
	plan_free(&check);

	struct sigaction old_term, old_int;
	install_commit_handlers(&old_term, &old_int);
	g_interrupted = 0;
	g_committing = g_session.handle;
	alpm_list_t *data = NULL;
	int rc = alpm_trans_commit(g_session.handle, &data);
	alpm_errno_t e = alpm_errno(g_session.handle);
	g_committing = NULL;
	restore_commit_handlers(&old_term, &old_int);
	if (rc < 0 && e == ALPM_ERR_FILE_CONFLICTS)
		explain_failure(e, data);
	alpm_list_free(data);
	if (rc < 0) {
		if (g_interrupted)
			snprintf(err, errlen, "interrupted: the transaction was aborted; "
					     "packages already committed before the interrupt stay installed");
		else if (e == ALPM_ERR_FILE_CONFLICTS)
			snprintf(err, errlen, "%s", g_err);
		else
			snprintf(err, errlen, "commit failed: %s", alpm_strerror(e));
		return g_interrupted ? TX_INTERRUPTED : TX_ERROR;
	}
	if (g_interrupted) {
		snprintf(err, errlen, "interrupted after the last operation");
		return TX_INTERRUPTED;
	}
	return TX_OK;
}
