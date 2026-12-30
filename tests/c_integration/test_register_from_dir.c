/*
 * Directory mass-load C integration test for Rusty Vessel.
 *
 * Exercises RUSTY_VESSEL_Server_register_records_from_dir: the best-effort
 * scan, the per-failure callback (file-level vs per-record), idempotent
 * reload, and the NULL-dir / missing-dir error returns.
 */

#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>
#include <rusty-vessel/rusty-vessel.h>
#include "vas.h"

struct fail_log {
	int count;		/* total failures reported */
	int file_level;		/* failures with record == NULL */
	int saw_alpha;		/* a failure whose record == "alpha" */
};

static void
on_failure(void *ud, const char *path, const char *record, const char *error)
{
	struct fail_log *fl = ud;

	fl->count++;
	AN(path);		/* contract: always non-null */
	AN(error);		/* contract: always non-null */
	if (record == NULL)
		fl->file_level++;
	else if (strcmp(record, "alpha") == 0)
		fl->saw_alpha = 1;
	printf("    failure: file=%s record=%s error=\"%s\"\n",
	    path, record ? record : "(file-level)", error);
}

static void
write_file(const char *dir, const char *name, const char *body)
{
	char p[2048];
	FILE *f;

	assert(snprintf(p, sizeof p, "%s/%s", dir, name) < (int)sizeof p);
	f = fopen(p, "w");
	AN(f);
	assert(fputs(body, f) >= 0);
	AZ(fclose(f));
}

static void
unlink_in(const char *dir, const char *name)
{
	char p[2048];

	assert(snprintf(p, sizeof p, "%s/%s", dir, name) < (int)sizeof p);
	AZ(unlink(p));
}

int main(void) {
	const char *tmp = getenv("TMPDIR");
	if (tmp == NULL || *tmp == '\0')
		tmp = "/tmp";

	char tempdir[1024];
	char socket_path[1024];
	char specs[1100];
	char specs2[1100];
	assert(snprintf(tempdir, sizeof tempdir, "%s/rusty-vessel-XXXXXX", tmp)
	    < (int)sizeof tempdir);
	AN(mkdtemp(tempdir));
	assert(snprintf(socket_path, sizeof socket_path, "%s/listen", tempdir)
	    < (int)sizeof socket_path);
	assert(snprintf(specs, sizeof specs, "%s/specs", tempdir)
	    < (int)sizeof specs);
	assert(snprintf(specs2, sizeof specs2, "%s/specs2", tempdir)
	    < (int)sizeof specs2);
	AZ(mkdir(specs, 0700));
	AZ(mkdir(specs2, 0700));

	RUSTY_VESSEL_Server *server =
	    RUSTY_VESSEL_Server_new(socket_path, NULL, NULL);
	AN(server);
	printf("  Created server\n");

	/*
	 * specs/ : three valid records across two files, one malformed
	 * file, one wrong-version file, and a non-.toml file that must be
	 * ignored entirely.
	 */
	write_file(specs, "a.toml",
	    "version = 6\n"
	    "[[records]]\nname = \"alpha\"\n"
	    "fields = [{ name = \"x\", type = \"u32\" }]\n"
	    "[[records]]\nname = \"beta\"\n"
	    "fields = [{ name = \"y\", type = \"str\" }]\n");
	write_file(specs, "b.toml",
	    "version = 6\n"
	    "[[records]]\nname = \"gamma\"\n"
	    "fields = [{ name = \"z\", type = \"f32\" }]\n");
	write_file(specs, "bad.toml", "garbage = [[[ not toml\n");
	write_file(specs, "old.toml",
	    "version = 999\n[[records]]\nname = \"old\"\n");
	write_file(specs, "README.txt", "not a spec file\n");

	/* Scenario A: best-effort scan. */
	struct fail_log fl;
	memset(&fl, 0, sizeof fl);
	int64_t loaded = RUSTY_VESSEL_Server_register_records_from_dir(
	    server, specs, on_failure, &fl);
	assert(loaded == 3);		/* alpha, beta, gamma */
	assert(fl.count == 2);		/* bad.toml + old.toml */
	assert(fl.file_level == 2);	/* both are file-level */
	assert(fl.saw_alpha == 0);
	printf("  Scenario A: loaded=%lld, failures=%d (file-level)\n",
	    (long long)loaded, fl.count);

	/* Scenario B: reloading the same directory is idempotent. */
	memset(&fl, 0, sizeof fl);
	loaded = RUSTY_VESSEL_Server_register_records_from_dir(
	    server, specs, on_failure, &fl);
	assert(loaded == 3);		/* re-registers, same ids */
	assert(fl.count == 2);
	printf("  Scenario B: idempotent reload loaded=%lld\n",
	    (long long)loaded);

	/*
	 * Scenario C: per-record conflict. "alpha" is already registered
	 * with %u32:x; redefining it as %u8:x must fail for that record
	 * only, while the fresh "delta" still registers.
	 */
	write_file(specs2, "conflict.toml",
	    "version = 6\n"
	    "[[records]]\nname = \"alpha\"\n"
	    "fields = [{ name = \"x\", type = \"u8\" }]\n"
	    "[[records]]\nname = \"delta\"\n"
	    "fields = [{ name = \"w\", type = \"u32\" }]\n");
	memset(&fl, 0, sizeof fl);
	loaded = RUSTY_VESSEL_Server_register_records_from_dir(
	    server, specs2, on_failure, &fl);
	assert(loaded == 1);		/* delta only */
	assert(fl.count == 1);
	assert(fl.saw_alpha == 1);	/* per-record failure carries name */
	assert(fl.file_level == 0);
	printf("  Scenario C: conflict reported per-record, sibling loaded\n");

	/* NULL callback is allowed: failures are simply not reported. */
	loaded = RUSTY_VESSEL_Server_register_records_from_dir(
	    server, specs, NULL, NULL);
	assert(loaded == 3);
	printf("  Scenario D: NULL callback tolerated, loaded=%lld\n",
	    (long long)loaded);

	/* NULL dir: INVALID_ARG, no last_error (caller-bug path). */
	RUSTY_VESSEL_last_error_clear();
	loaded = RUSTY_VESSEL_Server_register_records_from_dir(
	    server, NULL, NULL, NULL);
	assert(loaded == RUSTY_VESSEL_E_INVALID_ARG);
	AZ(RUSTY_VESSEL_last_error());
	printf("  Scenario E: NULL dir -> INVALID_ARG\n");

	/* Missing directory: GENERAL with last_error populated. */
	RUSTY_VESSEL_last_error_clear();
	char missing[1200];
	assert(snprintf(missing, sizeof missing, "%s/does-not-exist", tempdir)
	    < (int)sizeof missing);
	loaded = RUSTY_VESSEL_Server_register_records_from_dir(
	    server, missing, on_failure, &fl);
	assert(loaded == RUSTY_VESSEL_E_GENERAL);
	AN(RUSTY_VESSEL_last_error());
	printf("  Scenario F: missing dir -> GENERAL: %s\n",
	    RUSTY_VESSEL_last_error());
	RUSTY_VESSEL_last_error_clear();

	/* Cleanup. */
	unlink_in(specs, "a.toml");
	unlink_in(specs, "b.toml");
	unlink_in(specs, "bad.toml");
	unlink_in(specs, "old.toml");
	unlink_in(specs, "README.txt");
	AZ(rmdir(specs));
	unlink_in(specs2, "conflict.toml");
	AZ(rmdir(specs2));

	RUSTY_VESSEL_Server_destroy(&server);
	AZ(server);
	AZ(rmdir(tempdir));

	printf("test_register_from_dir: PASSED\n");
	return (0);
}
