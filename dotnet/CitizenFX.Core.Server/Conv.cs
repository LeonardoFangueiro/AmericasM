using System.Collections;
using System.Reflection;

namespace CitizenFX.Core;

/// <summary>Turns script values into FiveM types and back.</summary>
internal static class Conv
{
    /// <summary>A script value as <paramref name="t"/>, knowing FiveM's vectors and <see cref="Player"/>.</summary>
    public static object? In(object? v, Type t)
    {
        var under = Nullable.GetUnderlyingType(t) ?? t;
        if (v != null && under.IsInstanceOfType(v))
        {
            return v;
        }
        if (under == typeof(Vector3) || under == typeof(Vector2) || under == typeof(Vector4))
        {
            if (v is Dictionary<string, object?> m)
            {
                float F(string k) => m.TryGetValue(k, out var x) && x != null ? Convert.ToSingle(x) : 0f;
                if (under == typeof(Vector3)) return new Vector3(F("x"), F("y"), F("z"));
                if (under == typeof(Vector2)) return new Vector2(F("x"), F("y"));
                return new Vector4(F("x"), F("y"), F("z"), F("w"));
            }
            if (v is System.Numerics.Vector3 n3) return (Vector3)n3;
            if (v is List<object?> l && l.Count >= 2)
            {
                float G(int i) => i < l.Count && l[i] != null ? Convert.ToSingle(l[i]) : 0f;
                if (under == typeof(Vector3)) return new Vector3(G(0), G(1), G(2));
                if (under == typeof(Vector2)) return new Vector2(G(0), G(1));
                return new Vector4(G(0), G(1), G(2), G(3));
            }
            return v == null && t != under ? null : Activator.CreateInstance(under);
        }
        if (under == typeof(Player))
        {
            return v == null ? null : Player.FromHandle(Convert.ToString(v, System.Globalization.CultureInfo.InvariantCulture) ?? "0");
        }
        return AmericasM.Codec.To(v, t);
    }

    /// <summary>A value for the script API: FiveM vectors become tables, players their id.</summary>
    public static object? Out(object? v) => v switch
    {
        null => null,
        Vector3 a => (System.Numerics.Vector3)a,
        Vector2 a => (System.Numerics.Vector2)a,
        Vector4 a => (System.Numerics.Vector4)a,
        Player p => p.Id,
        string => v,
        IDictionary => v,
        object?[] arr => arr.Select(Out).ToArray(),
        IList list when list.GetType().IsGenericType => list.Cast<object?>().Select(Out).ToList(),
        _ => v,
    };

    public static object?[] OutAll(object?[] args) => args.Select(Out).ToArray();

    /// <summary>
    /// A delegate the script API can call with any arguments: it fills <paramref name="d"/>'s
    /// parameters (FiveM types, <see cref="FromSourceAttribute"/>) and returns its result as a script value.
    /// </summary>
    public static Delegate Wrap(Delegate d) => new Func<object?[], object?>(new Invoker(d, null).Run);

    /// <summary>Same as <see cref="Wrap(Delegate)"/> for a method of <paramref name="target"/>.</summary>
    public static Delegate Wrap(MethodInfo m, object? target) =>
        new Func<object?[], object?>(new Invoker(null, (m, target)).Run);

    sealed class Invoker(Delegate? d, (MethodInfo m, object? target)? method)
    {
        public object? Run(params object?[] args)
        {
            var m = d?.Method ?? method!.Value.m;
            var ps = m.GetParameters();
            var call = new object?[ps.Length];
            var k = 0;
            for (var i = 0; i < ps.Length; i++)
            {
                var p = ps[i];
                if (p.GetCustomAttribute<FromSourceAttribute>() != null)
                {
                    call[i] = SourceAs(p.ParameterType);
                    continue;
                }
                if (p.GetCustomAttribute<ParamArrayAttribute>() != null)
                {
                    var element = p.ParameterType.GetElementType()!;
                    var rest = args.Skip(k).ToArray();
                    var array = Array.CreateInstance(element, rest.Length);
                    for (var r = 0; r < rest.Length; r++)
                    {
                        array.SetValue(In(rest[r], element), r);
                    }
                    call[i] = array;
                    k = args.Length;
                    continue;
                }
                call[i] = k < args.Length
                    ? In(args[k++], p.ParameterType)
                    : p.HasDefaultValue ? p.DefaultValue : (p.ParameterType.IsValueType ? Activator.CreateInstance(p.ParameterType) : null);
            }
            var result = d != null ? d.DynamicInvoke(call) : m.Invoke(method!.Value.target, call);
            return Out(result);
        }
    }

    static object? SourceAs(Type t)
    {
        var src = AmericasM.BaseScript.Source;
        if (t == typeof(Player))
        {
            return src > 0 ? Player.FromHandle(src.ToString(System.Globalization.CultureInfo.InvariantCulture)) : null;
        }
        if (t == typeof(string))
        {
            return src.ToString(System.Globalization.CultureInfo.InvariantCulture);
        }
        return AmericasM.Codec.To(src, t);
    }
}
