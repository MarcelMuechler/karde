/* Write a synthetic wtmp file to stdout, outside the system's login accounting. */
#include <stdio.h>
#include <utmpx.h>

static int session(int index, int closed)
{
    const char *users[] = {"alice", "bob", "analyst", "operator-long"};
    const char *hosts[] = {"127.0.0.1", "", "console", "very-long.example.test"};
    struct utmpx record = {0};

    record.ut_type = USER_PROCESS;
    record.ut_pid = 400 + index;
    record.ut_tv.tv_sec = 1796904000 + index * 7200;
    snprintf(record.ut_line, sizeof(record.ut_line), "pts/%d", index);
    snprintf(record.ut_user, sizeof(record.ut_user), "%s", users[index % 4]);
    snprintf(record.ut_host, sizeof(record.ut_host), "%s", hosts[index % 4]);
    if (fwrite(&record, sizeof(record), 1, stdout) != 1)
        return 0;
    if (!closed)
        return 1;

    record.ut_type = DEAD_PROCESS;
    record.ut_user[0] = '\0';
    record.ut_host[0] = '\0';
    record.ut_tv.tv_sec += 60 * (index + 2);
    return fwrite(&record, sizeof(record), 1, stdout) == 1;
}

int main(void)
{
    for (int i = 0; i < 24; ++i)
        if (!session(i, i < 22))
            return 1;
    return fflush(stdout) == EOF;
}
