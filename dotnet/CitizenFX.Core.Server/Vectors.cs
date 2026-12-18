namespace CitizenFX.Core;

/// <summary>FiveM's 3D vector.</summary>
public struct Vector3 : IEquatable<Vector3>
{
    public float X, Y, Z;

    public Vector3(float x, float y, float z)
    {
        X = x;
        Y = y;
        Z = z;
    }

    public Vector3(float value) : this(value, value, value) { }

    public static readonly Vector3 Zero = new(0f, 0f, 0f);
    public static readonly Vector3 One = new(1f, 1f, 1f);
    public static readonly Vector3 UnitX = new(1f, 0f, 0f);
    public static readonly Vector3 UnitY = new(0f, 1f, 0f);
    public static readonly Vector3 UnitZ = new(0f, 0f, 1f);

    public float Length() => MathF.Sqrt(LengthSquared());
    public float LengthSquared() => X * X + Y * Y + Z * Z;

    public void Normalize()
    {
        var l = Length();
        if (l > 0f)
        {
            X /= l;
            Y /= l;
            Z /= l;
        }
    }

    public Vector3 Normalized
    {
        get
        {
            var v = this;
            v.Normalize();
            return v;
        }
    }

    public float DistanceToSquared(Vector3 o) => DistanceSquared(this, o);
    public float DistanceToSquared2D(Vector3 o) => (X - o.X) * (X - o.X) + (Y - o.Y) * (Y - o.Y);
    public float DistanceTo(Vector3 o) => Distance(this, o);
    public float DistanceTo2D(Vector3 o) => MathF.Sqrt(DistanceToSquared2D(o));

    public static float Distance(Vector3 a, Vector3 b) => MathF.Sqrt(DistanceSquared(a, b));
    public static float DistanceSquared(Vector3 a, Vector3 b) => (a - b).LengthSquared();
    public static float Dot(Vector3 a, Vector3 b) => a.X * b.X + a.Y * b.Y + a.Z * b.Z;
    public static Vector3 Cross(Vector3 a, Vector3 b) =>
        new(a.Y * b.Z - a.Z * b.Y, a.Z * b.X - a.X * b.Z, a.X * b.Y - a.Y * b.X);
    public static Vector3 Lerp(Vector3 a, Vector3 b, float t) => a + (b - a) * t;

    public static Vector3 operator +(Vector3 a, Vector3 b) => new(a.X + b.X, a.Y + b.Y, a.Z + b.Z);
    public static Vector3 operator -(Vector3 a, Vector3 b) => new(a.X - b.X, a.Y - b.Y, a.Z - b.Z);
    public static Vector3 operator -(Vector3 a) => new(-a.X, -a.Y, -a.Z);
    public static Vector3 operator *(Vector3 a, float s) => new(a.X * s, a.Y * s, a.Z * s);
    public static Vector3 operator *(float s, Vector3 a) => a * s;
    public static Vector3 operator /(Vector3 a, float s) => new(a.X / s, a.Y / s, a.Z / s);
    public static bool operator ==(Vector3 a, Vector3 b) => a.Equals(b);
    public static bool operator !=(Vector3 a, Vector3 b) => !a.Equals(b);

    public static implicit operator System.Numerics.Vector3(Vector3 v) => new(v.X, v.Y, v.Z);
    public static implicit operator Vector3(System.Numerics.Vector3 v) => new(v.X, v.Y, v.Z);

    public bool Equals(Vector3 o) => X == o.X && Y == o.Y && Z == o.Z;
    public override bool Equals(object? obj) => obj is Vector3 v && Equals(v);
    public override int GetHashCode() => HashCode.Combine(X, Y, Z);
    public override string ToString() =>
        string.Format(System.Globalization.CultureInfo.InvariantCulture, "X:{0} Y:{1} Z:{2}", X, Y, Z);
}

/// <summary>FiveM's 2D vector.</summary>
public struct Vector2 : IEquatable<Vector2>
{
    public float X, Y;

    public Vector2(float x, float y)
    {
        X = x;
        Y = y;
    }

    public float Length() => MathF.Sqrt(X * X + Y * Y);
    public static Vector2 operator +(Vector2 a, Vector2 b) => new(a.X + b.X, a.Y + b.Y);
    public static Vector2 operator -(Vector2 a, Vector2 b) => new(a.X - b.X, a.Y - b.Y);
    public static Vector2 operator *(Vector2 a, float s) => new(a.X * s, a.Y * s);
    public static implicit operator System.Numerics.Vector2(Vector2 v) => new(v.X, v.Y);
    public static implicit operator Vector2(System.Numerics.Vector2 v) => new(v.X, v.Y);
    public bool Equals(Vector2 o) => X == o.X && Y == o.Y;
    public override bool Equals(object? obj) => obj is Vector2 v && Equals(v);
    public override int GetHashCode() => HashCode.Combine(X, Y);
}

/// <summary>FiveM's 4D vector (coordinates plus heading).</summary>
public struct Vector4 : IEquatable<Vector4>
{
    public float X, Y, Z, W;

    public Vector4(float x, float y, float z, float w)
    {
        X = x;
        Y = y;
        Z = z;
        W = w;
    }

    public Vector4(Vector3 v, float w) : this(v.X, v.Y, v.Z, w) { }

    public static implicit operator System.Numerics.Vector4(Vector4 v) => new(v.X, v.Y, v.Z, v.W);
    public static implicit operator Vector4(System.Numerics.Vector4 v) => new(v.X, v.Y, v.Z, v.W);
    public bool Equals(Vector4 o) => X == o.X && Y == o.Y && Z == o.Z && W == o.W;
    public override bool Equals(object? obj) => obj is Vector4 v && Equals(v);
    public override int GetHashCode() => HashCode.Combine(X, Y, Z, W);
}
