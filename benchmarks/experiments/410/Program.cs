using System;
using Microsoft.Extensions.Logging;
using Microsoft.Extensions.Logging.Console;

var mode = args[0];
using var factory = LoggerFactory.Create(builder => builder.AddSimpleConsole(options =>
{
    options.ColorBehavior = mode == "ansi" ? LoggerColorBehavior.Enabled : LoggerColorBehavior.Disabled;
    options.IncludeScopes = true;
    options.SingleLine = mode == "single";
    if (mode == "timestamp")
        options.TimestampFormat = "'2026-03-04T11:00:00Z '";
}));
var logger = factory.CreateLogger("Example.Service");
var id = new EventId(12);
var exception = new InvalidOperationException("request failed");

switch (mode)
{
    case "exception":
        logger.LogError(id, exception, "");
        break;
    case "text":
        logger.LogError(id, "{Message}", exception.ToString());
        break;
    case "scope":
        using (logger.BeginScope("tenant=west"))
            logger.LogInformation(id, "");
        break;
    case "arrow":
        logger.LogInformation(id, "=> tenant=west");
        break;
    case "multiline":
        using (logger.BeginScope("tenant=west"))
            logger.LogError(id, exception, "request failed\nretry queued");
        break;
    default:
        logger.LogInformation(id, "request completed for route 17");
        logger.LogInformation(id, "request completed for route 23");
        logger.LogWarning(new EventId(-1), "upstream returned status 503");
        break;
}
