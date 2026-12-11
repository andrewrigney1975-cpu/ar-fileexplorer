using System.Security.Cryptography;

namespace FileExplorer.Services;

/// Recursive duplicate-file scan: groups by size first (cheap), then hashes only files that
/// share a size, so most of a tree never needs to be read at all.
public static class DuplicateFinderService
{
    public static Task<List<List<string>>> FindDuplicatesAsync(string rootPath, CancellationToken cancellationToken)
    {
        return Task.Run(() =>
        {
            var bySize = new Dictionary<long, List<string>>();

            foreach (var file in Directory.EnumerateFiles(rootPath, "*", SearchOption.AllDirectories))
            {
                cancellationToken.ThrowIfCancellationRequested();

                long length;
                try
                {
                    length = new FileInfo(file).Length;
                }
                catch (IOException) { continue; }
                catch (UnauthorizedAccessException) { continue; }

                if (length == 0)
                {
                    continue; // empty files are trivially "identical" and not a useful result
                }

                if (!bySize.TryGetValue(length, out var sameSize))
                {
                    sameSize = new List<string>();
                    bySize[length] = sameSize;
                }

                sameSize.Add(file);
            }

            var duplicateGroups = new List<List<string>>();

            foreach (var candidates in bySize.Values)
            {
                if (candidates.Count < 2)
                {
                    continue;
                }

                cancellationToken.ThrowIfCancellationRequested();

                var byHash = new Dictionary<string, List<string>>();
                foreach (var file in candidates)
                {
                    string hash;
                    try
                    {
                        using var stream = File.OpenRead(file);
                        hash = Convert.ToHexString(SHA256.HashData(stream));
                    }
                    catch (IOException) { continue; }
                    catch (UnauthorizedAccessException) { continue; }

                    if (!byHash.TryGetValue(hash, out var sameHash))
                    {
                        sameHash = new List<string>();
                        byHash[hash] = sameHash;
                    }

                    sameHash.Add(file);
                }

                duplicateGroups.AddRange(byHash.Values.Where(g => g.Count > 1));
            }

            return duplicateGroups;
        }, cancellationToken);
    }

    /// Index-backed duplicate scan: takes every file's size from the search index instead of walking
    /// the tree, so only files that share a size with another file are ever opened - and those are
    /// hashed from disk here (the index stores no hashes). Only valid when the location is covered
    /// by the search index - see SearchIndexService.IsPathIndexed. Index rows whose file has since
    /// vanished are dropped.
    public static Task<List<List<string>>> FindDuplicatesFromIndexAsync(string rootPath, CancellationToken cancellationToken)
    {
        return Task.Run(() =>
        {
            var bySize = new Dictionary<long, List<IndexedFile>>();

            foreach (var file in SearchIndexService.GetIndexedFilesUnder(rootPath))
            {
                cancellationToken.ThrowIfCancellationRequested();

                if (file.SizeBytes == 0 || !File.Exists(file.Path))
                {
                    continue;
                }

                if (!bySize.TryGetValue(file.SizeBytes, out var sameSize))
                {
                    sameSize = new List<IndexedFile>();
                    bySize[file.SizeBytes] = sameSize;
                }

                sameSize.Add(file);
            }

            var duplicateGroups = new List<List<string>>();

            foreach (var candidates in bySize.Values)
            {
                if (candidates.Count < 2)
                {
                    continue;
                }

                cancellationToken.ThrowIfCancellationRequested();

                var byHash = new Dictionary<string, List<string>>();
                foreach (var file in candidates)
                {
                    var hash = HashFromDisk(file.Path);
                    if (hash is null)
                    {
                        continue;
                    }

                    if (!byHash.TryGetValue(hash, out var sameHash))
                    {
                        sameHash = new List<string>();
                        byHash[hash] = sameHash;
                    }

                    sameHash.Add(file.Path);
                }

                duplicateGroups.AddRange(byHash.Values.Where(g => g.Count > 1));
            }

            return duplicateGroups;
        }, cancellationToken);
    }

    /// MD5 of a file read from disk.
    private static string? HashFromDisk(string path)
    {
        try
        {
            using var stream = File.OpenRead(path);
            return Convert.ToHexString(MD5.HashData(stream));
        }
        catch (IOException) { return null; }
        catch (UnauthorizedAccessException) { return null; }
    }
}
