So i've been using vscode to connect to this server and run the claude code CLI. Now I know there is a plugin but it always breaks and it's not the UI/UX that im a fan off.

I find myself taking terminals making those my main windows and just talking to them verbatim. I then have a file explorer open on the left. and I have some plugins that let me view photos and shit like that.

wefwefwef
I think it's time for a custom IDE that is built around my vibe coding practices. I like that we can run locally or connect to a server and run a server that allows us to connect and get Bash access, file access, and all that jazz.

![filettabs example](filetabs.png) so looking at this example I think it would be cool to have the viewport in the middle with tabs on the top. It should have 2 rows. The top row is the different claude code sessions. For now we should do Console view, but it would be nice to have a conversation view like online for claude.ai. We can talk back and forth. I should be able to send images, files, use voice, all that jazz. Then Send my message and then watch its output as it works. Below on the second row will be the files that current worktree is on.

Every "Session" would show what claude gives back as a title and below should show all the files being changed. We should have a really good GIT integration cause ideally our worktree would be it's own branch and then when the prompt is done working we would be able to view the diffs from master. It should be like github, you can view the files side by side or see it in one file and see the changes of added removed changed. Then just being able to see the new file view. 

As claude is working it would be good to show which file is being edited where. We probably need to figure agents out since sometimes I do spawn multiple agents to swarm. You would still see files on tghe second bar, its just there would be little icons denoting which agents have worked on the file and we can view what they have done.

When we like what we got we can merge back into master through a PR if using github or just a merge if using local git. Then that should end a session. 

I would like to write this in RUST so we are extra performant.

I have been saying claude code, but honestly I would like to be able to use any kind of model not just claude. I just like Claude Code.