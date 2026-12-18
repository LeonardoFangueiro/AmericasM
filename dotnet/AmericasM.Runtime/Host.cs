using System.Reflection;
using System.Runtime.InteropServices;
using System.Runtime.Loader;
using System.Text;

namespace AmericasM;

/// <summary>
/// The entry points americasm-server calls (through hostfxr), and the
/// calls back into it. Every call happens on the server's simulation
/// thread, one at a time.
/// </summary>
/// <remarks>
/// Values cross as UTF-8 JSON. Besides plain JSON, <c>{"__fn": id}</c> is a
/// C# delegate handed to the server, <c>{"__luafn": ref}</c> a function of
/// the resource's Lua side, and <c>{"__vec": [x, y, z]}</c> a vector.
/// Buffers the server returns are given back with its free function;
/// buffers returned to it are freed with <see cref="Free"/>.
/// </remarks>
public static unsafe class Host
{
    // invoke(resource, name, nameLen, json, jsonLen, out json, out len) -> 0 or error
    static delegate* unmanaged<ulong, byte*, int, byte*, int, byte**, int*, int> invoke;
    // call_ref(resource, ref, json, jsonLen, out json, out len) -> 0 or error
    static delegate* unmanaged<ulong, long, byte*, int, byte**, int*, int> callRef;
    // free(buffer, len)
    static delegate* unmanaged<byte*, int, void> freeNative;

    static readonly Dictionary<ulong, Resource> Resources = new();

    [UnmanagedCallersOnly]
    public static int Boot(IntPtr invokeFn, IntPtr callRefFn, IntPtr freeFn)
    {
        try
        {
            invoke = (delegate* unmanaged<ulong, byte*, int, byte*, int, byte**, int*, int>)invokeFn;
            callRef = (delegate* unmanaged<ulong, long, byte*, int, byte**, int*, int>)callRefFn;
            freeNative = (delegate* unmanaged<byte*, int, void>)freeFn;
            // Numbers and dates read and write the same on every server.
            System.Globalization.CultureInfo.DefaultThreadCurrentCulture = System.Globalization.CultureInfo.InvariantCulture;
            System.Globalization.CultureInfo.CurrentCulture = System.Globalization.CultureInfo.InvariantCulture;
            return 0;
        }
        catch
        {
            return 1;
        }
    }

    /// <summary>Loads a resource's assembly and starts its scripts.</summary>
    [UnmanagedCallersOnly]
    public static int Load(ulong handle, byte* path, int pathLen, byte** outText, int* outLen)
    {
        try
        {
            var raw = Encoding.UTF8.GetString(path, pathLen);
            string file;
            string? rootDir = null;
            var sep = raw.IndexOf('\0');
            if (sep >= 0)
            {
                rootDir = raw[..sep];
                file = raw[(sep + 1)..];
            }
            else
            {
                file = raw;
            }
            if (!Resources.TryGetValue(handle, out var r))
            {
                r = new Resource(handle);
                Resources[handle] = r;
            }
            r.Enter(() => r.LoadAssembly(file, rootDir));
            return 0;
        }
        catch (Exception e)
        {
            Give(Describe(e), outText, outLen);
            return 1;
        }
    }

    /// <summary>Runs a delegate the server was handed: <c>{"args": [...], "source": n}</c>.</summary>
    [UnmanagedCallersOnly]
    public static int Dispatch(ulong handle, long fn, byte* json, int len, byte** outText, int* outLen)
    {
        try
        {
            if (!Resources.TryGetValue(handle, out var r))
            {
                throw new InvalidOperationException("the resource is not loaded");
            }
            var call = Codec.Parse(new ReadOnlySpan<byte>(json, len)) as Dictionary<string, object?>
                ?? throw new InvalidOperationException("bad call");
            var args = call.TryGetValue("args", out var a) && a is List<object?> l ? l : new List<object?>();
            var source = call.TryGetValue("source", out var s) ? s : null;
            object? result = null;
            r.Enter(() => result = r.Run(fn, args, source));
            Give(Codec.Write(result, r), outText, outLen);
            return 0;
        }
        catch (Exception e)
        {
            Give(Describe(e), outText, outLen);
            return 1;
        }
    }

    /// <summary>The resource stopped: its scripts and assembly go.</summary>
    [UnmanagedCallersOnly]
    public static void Unload(ulong handle)
    {
        try
        {
            if (Resources.Remove(handle, out var r))
            {
                r.Unload();
            }
        }
        catch
        {
            // Never allow a managed exception to escape [UnmanagedCallersOnly] and FailFast-abort the server.
        }
    }

    /// <summary>Frees a buffer this side returned.</summary>
    [UnmanagedCallersOnly]
    public static void Free(IntPtr buffer)
    {
        try
        {
            if (buffer != IntPtr.Zero)
            {
                Marshal.FreeHGlobal(buffer);
            }
        }
        catch
        {
            // Never allow an exception to escape [UnmanagedCallersOnly].
        }
    }

    static string Describe(Exception e)
    {
        while (e.InnerException is { } inner
            && (e is TargetInvocationException
                || (e is FileLoadException && inner is UnauthorizedAccessException)))
        {
            e = inner;
        }
        return $"{e.GetType().Name}: {e.Message}";
    }

    static void Give(string text, byte** outText, int* outLen)
    {
        var bytes = Encoding.UTF8.GetBytes(text);
        var p = (byte*)Marshal.AllocHGlobal(Math.Max(bytes.Length, 1));
        bytes.CopyTo(new Span<byte>(p, bytes.Length));
        *outText = p;
        *outLen = bytes.Length;
    }

    /// <summary>Calls a function of the resource's Lua side by its global name.</summary>
    internal static List<object?> Invoke(Resource r, string name, object?[] args)
    {
        var nameBytes = Encoding.UTF8.GetBytes(name);
        var json = Encoding.UTF8.GetBytes(Codec.Write(args, r));
        byte* outText = null;
        int outLen = 0;
        int rc;
        fixed (byte* n = nameBytes)
        fixed (byte* j = json)
        {
            rc = invoke(r.Handle, n, nameBytes.Length, j, json.Length, &outText, &outLen);
        }
        return Answer(r, rc, outText, outLen, name);
    }

    /// <summary>Calls a Lua function the resource was handed.</summary>
    internal static List<object?> CallRef(Resource r, long reference, object?[] args)
    {
        var json = Encoding.UTF8.GetBytes(Codec.Write(args, r));
        byte* outText = null;
        int outLen = 0;
        int rc;
        fixed (byte* j = json)
        {
            rc = callRef(r.Handle, reference, j, json.Length, &outText, &outLen);
        }
        return Answer(r, rc, outText, outLen, "a Lua function");
    }

    static List<object?> Answer(Resource r, int rc, byte* text, int len, string what)
    {
        try
        {
            var span = new ReadOnlySpan<byte>(text, len);
            if (rc != 0)
            {
                throw new LuaException($"{what}: {Encoding.UTF8.GetString(span)}");
            }
            return Codec.Parse(span, r) as List<object?> ?? new List<object?>();
        }
        finally
        {
            if (text != null)
            {
                freeNative(text, len);
            }
        }
    }
}

/// <summary>An error the Lua side raised.</summary>
public sealed class LuaException(string message) : Exception(message);

/// <summary>One resource's C# side: its assembly, scripts and delegates.</summary>
internal sealed class Resource
{
    [ThreadStatic] static Resource? current;

    public ulong Handle { get; }
    readonly List<BaseScript> scripts = new();
    readonly Dictionary<long, Delegate> delegates = new();
    readonly Dictionary<Delegate, long> ids = new(ReferenceEqualityComparer.Instance);
    long nextId = 1;
    readonly Scheduler scheduler = new();
    readonly Action onTick;
    ResourceContext? context;
    bool ticking;

    public Resource(ulong handle)
    {
        Handle = handle;
        onTick = OnTick;
    }

    /// <summary>Current number of registered managed delegates (used by leak regression tests).</summary>
    internal int DelegateCount => delegates.Count;

    /// <summary>The resource whose call is running.</summary>
    public static Resource Current =>
        current ?? throw new InvalidOperationException("no resource is running (called off the server's thread?)");

    public Scheduler Scheduler => scheduler;

    public object? Source { get; private set; }

    public void Enter(Action action)
    {
        var before = current;
        var context = SynchronizationContext.Current;
        current = this;
        SynchronizationContext.SetSynchronizationContext(scheduler);
        try
        {
            action();
            scheduler.Pump();
        }
        finally
        {
            current = before;
            SynchronizationContext.SetSynchronizationContext(context);
        }
    }

    public void LoadAssembly(string file, string? rootDir = null)
    {
        var full = ResourceContext.ResolveRealPath(file);
        var root = string.IsNullOrEmpty(rootDir)
            ? ResourceContext.ResolveRealPath(Path.GetDirectoryName(full)!)
            : ResourceContext.ResolveRealPath(rootDir);
        if (!ResourceContext.IsPathInsideRoot(full, root))
        {
            throw new UnauthorizedAccessException($"assembly '{Path.GetFileName(file)}' resolves outside resource root");
        }
        context ??= new ResourceContext(Path.GetFileName(file), root);
        context.Probe(Path.GetDirectoryName(full)!);
        var assembly = context.LoadFromAssemblyPath(full);
        var found = assembly.GetTypes()
            .Where(t => t.IsSubclassOf(typeof(BaseScript)) && !t.IsAbstract)
            .ToList();
        foreach (var t in found)
        {
            var script = (BaseScript)(Activator.CreateInstance(t, nonPublic: true)
                ?? throw new InvalidOperationException($"{t.Name} could not be made"));
            script.Attach(this);
            scripts.Add(script);
        }
        if (!ticking)
        {
            ticking = true;
            // Register the cached tick callback once on Lua's `OnTick` so ticking allocates
            // zero delegates and zero Lua closures per tick (closes PR53-01 30 Hz leak).
            Host.Invoke(this, "OnTick", new object?[] { onTick });
        }
    }

    void OnTick()
    {
        scheduler.Advance();
        foreach (var s in scripts)
        {
            s.RunTicks();
        }
    }

    public long IdOf(Delegate d)
    {
        if (!ids.TryGetValue(d, out var id))
        {
            id = nextId++;
            ids[d] = id;
            delegates[id] = d;
        }
        return id;
    }

    public object? Run(long id, List<object?> args, object? source)
    {
        if (!delegates.TryGetValue(id, out var d))
        {
            throw new InvalidOperationException($"no delegate {id}");
        }
        var before = Source;
        Source = source;
        try
        {
            return Codec.Call(d, args);
        }
        finally
        {
            Source = before;
        }
    }

    public void Unload()
    {
        scripts.Clear();
        delegates.Clear();
        ids.Clear();
        context?.Unload();
        context = null;
    }

    /// <summary>
    /// The resource's own assemblies, and the libraries they reference from
    /// beside them; AmericasM.Runtime itself comes from where the server
    /// loaded it, so the scripts share its types.
    /// </summary>
    sealed class ResourceContext(string name, string rootDir) : AssemblyLoadContext(name, isCollectible: true)
    {
        static readonly AssemblyLoadContext Runtime =
            GetLoadContext(typeof(Resource).Assembly) ?? Default;

        static readonly Lazy<Assembly?> CitizenFxApi = new(() =>
        {
            var dir = Path.GetDirectoryName(typeof(Resource).Assembly.Location);
            var file = string.IsNullOrEmpty(dir) ? null : Path.Combine(dir, "CitizenFX.Core.Server.dll");
            return file != null && File.Exists(file) ? Runtime.LoadFromAssemblyPath(file) : null;
        });

        static readonly StringComparison PathComparison = OperatingSystem.IsWindows()
            ? StringComparison.OrdinalIgnoreCase
            : StringComparison.Ordinal;

        readonly string canonicalRoot = EnsureTrailingSeparator(ResolveRealPath(rootDir));
        readonly List<string> folders = new();

        /// <summary>Also looks for referenced libraries in <paramref name="folder"/>.</summary>
        public void Probe(string folder)
        {
            var resolved = ResolveRealPath(folder);
            if (!IsPathInsideRoot(resolved, canonicalRoot))
            {
                throw new UnauthorizedAccessException("probe directory resolves outside resource root");
            }
            if (!folders.Contains(resolved))
            {
                folders.Add(resolved);
            }
        }

        internal static bool IsSafeAssemblyName(string? name)
        {
            if (string.IsNullOrWhiteSpace(name))
            {
                return false;
            }
            if (name.Contains('/') || name.Contains('\\') || name.Contains("..") || name.Contains('\0'))
            {
                return false;
            }
            return Path.GetFileName(name) == name;
        }

        internal static string StripVerbatimPrefix(string path) =>
            OperatingSystem.IsWindows() && path.StartsWith(@"\\?\", StringComparison.Ordinal)
                ? path[4..]
                : path;

        internal static string EnsureTrailingSeparator(string path)
        {
            var clean = StripVerbatimPrefix(Path.GetFullPath(path))
                .TrimEnd(Path.DirectorySeparatorChar, Path.AltDirectorySeparatorChar);
            return clean + Path.DirectorySeparatorChar;
        }

        /// <summary>
        /// Resolves symlinks/junctions across every existing directory component and the final file
        /// so transitive `.dll` loads cannot escape the resource's canonical <c>root_dir</c>.
        /// </summary>
        internal static string ResolveRealPath(string rawPath)
        {
            var full = StripVerbatimPrefix(Path.GetFullPath(StripVerbatimPrefix(rawPath)));
            var root = Path.GetPathRoot(full);
            if (string.IsNullOrEmpty(root))
            {
                return full;
            }
            var relative = full[root.Length..];
            var current = root;
            var parts = relative.Split(
                new[] { Path.DirectorySeparatorChar, Path.AltDirectorySeparatorChar },
                StringSplitOptions.RemoveEmptyEntries);
            foreach (var part in parts)
            {
                current = Path.Combine(current, part);
                FileSystemInfo? info = Directory.Exists(current)
                    ? new DirectoryInfo(current)
                    : File.Exists(current) ? new FileInfo(current) : null;
                if (info?.LinkTarget != null)
                {
                    var target = info.ResolveLinkTarget(returnFinalTarget: true);
                    if (target != null)
                    {
                        current = StripVerbatimPrefix(Path.GetFullPath(target.FullName));
                    }
                }
            }
            return StripVerbatimPrefix(Path.GetFullPath(current));
        }

        internal static bool IsPathInsideRoot(string candidatePath, string rootDir)
        {
            var normalizedCandidate = StripVerbatimPrefix(Path.GetFullPath(candidatePath))
                .TrimEnd(Path.DirectorySeparatorChar, Path.AltDirectorySeparatorChar);
            var normalizedRootWithSep = EnsureTrailingSeparator(rootDir);
            var normalizedRootNoSep = normalizedRootWithSep.TrimEnd(Path.DirectorySeparatorChar);
            return string.Equals(normalizedCandidate, normalizedRootNoSep, PathComparison)
                || normalizedCandidate.StartsWith(normalizedRootWithSep, PathComparison);
        }

        protected override Assembly? Load(AssemblyName assemblyName)
        {
            if (string.IsNullOrEmpty(assemblyName.Name))
            {
                return null;
            }
            if (assemblyName.Name == typeof(Resource).Assembly.GetName().Name)
            {
                return Runtime.LoadFromAssemblyName(assemblyName);
            }
            // FiveM's server C# API ships beside the runtime and is shared by every resource.
            if (assemblyName.Name is "CitizenFX.Core.Server" or "CitizenFX.Core")
            {
                return CitizenFxApi.Value;
            }
            if (!IsSafeAssemblyName(assemblyName.Name))
            {
                throw new UnauthorizedAccessException($"disallowed assembly reference name '{assemblyName.Name}'");
            }
            foreach (var folder in folders)
            {
                var file = Path.Combine(folder, assemblyName.Name + ".dll");
                if (Path.Exists(file))
                {
                    var realPath = ResolveRealPath(file);
                    if (!IsPathInsideRoot(realPath, canonicalRoot))
                    {
                        throw new UnauthorizedAccessException(
                            $"referenced assembly '{assemblyName.Name}' resolves outside resource root");
                    }
                    return LoadFromAssemblyPath(realPath);
                }
            }
            // The framework's own assemblies.
            return null;
        }
    }
}

/// <summary>
/// Where a resource's <c>await</c>s continue: on the server's thread, at
/// its next call or tick. Also keeps <see cref="BaseScript.Delay"/>'s
/// timers.
/// </summary>
internal sealed class Scheduler : SynchronizationContext
{
    readonly Queue<(SendOrPostCallback, object?)> queue = new();
    readonly List<(long due, TaskCompletionSource done)> timers = new();

    public override void Post(SendOrPostCallback d, object? state)
    {
        lock (queue)
        {
            queue.Enqueue((d, state));
        }
    }

    public override void Send(SendOrPostCallback d, object? state) => d(state);

    public void Pump()
    {
        for (var n = 0; n < 10_000; n++)
        {
            (SendOrPostCallback, object?) next;
            lock (queue)
            {
                if (queue.Count == 0)
                {
                    return;
                }
                next = queue.Dequeue();
            }
            next.Item1(next.Item2);
        }
    }

    public Task Delay(int ms)
    {
        var done = new TaskCompletionSource();
        timers.Add((Environment.TickCount64 + Math.Max(ms, 0), done));
        return done.Task;
    }

    /// <summary>Ends the timers that are due.</summary>
    public void Advance()
    {
        var now = Environment.TickCount64;
        var due = timers.Where(t => t.due <= now).ToList();
        timers.RemoveAll(t => t.due <= now);
        foreach (var t in due)
        {
            t.done.SetResult();
        }
    }
}
